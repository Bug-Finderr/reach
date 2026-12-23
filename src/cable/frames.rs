//! The bytes on the cable: USB NCM blocks full of Ethernet frames, and the few packets this side answers itself.

use std::net::Ipv4Addr;

pub type EthernetAddress = [u8; 6];
pub const BROADCAST: EthernetAddress = [0xff; 6];
pub const IPV4: u16 = 0x0800;
pub const ARP: u16 = 0x0806;
pub const ETHERNET: usize = 14;

fn u16_at(data: &[u8], at: usize) -> Option<usize> {
    Some(u16::from_le_bytes(data.get(at..at + 2)?.try_into().ok()?) as usize)
}

/// Every offset comes from the other side, so each one is checked.
pub fn unpack<'a>(block: &'a [u8], mut each: impl FnMut(&'a [u8])) -> Option<()> {
    if block.get(..4)? != b"NCMH" || u16_at(block, 4)? != 12 {
        return None;
    }
    let len = match u16_at(block, 8)? {
        0 => block.len(),
        len => len,
    };
    let block = block.get(..len)?;
    let mut table = u16_at(block, 10)?;
    for _ in 0..32 {
        if table < 12 || block.get(table..table + 4)? != b"NCM0" {
            return None;
        }
        let end = table + u16_at(block, table + 4)?;
        let mut entry = table + 8;
        while entry + 4 <= end {
            let (at, len) = (u16_at(block, entry)?, u16_at(block, entry + 2)?);
            if at == 0 || len == 0 {
                break;
            }
            let frame = block.get(at..at + len)?;
            if len >= ETHERNET {
                each(frame);
            }
            entry += 4;
        }
        table = u16_at(block, table + 6)?;
        if table == 0 {
            return Some(());
        }
    }
    None
}

#[derive(Clone, Copy, Debug)]
pub struct Shape {
    pub max: usize,
    pub divisor: usize,
    pub remainder: usize,
    pub align: usize,
    pub frames: usize,
    /// Size of a USB packet. A block that is an exact multiple of it would not look finished.
    pub packet: usize,
}

pub struct Packer {
    shape: Shape,
    sequence: u16,
    block: Vec<u8>,
    frames: Vec<(u16, u16)>,
}

impl Packer {
    pub fn new(shape: Shape) -> Packer {
        Packer { shape, sequence: 0, block: Vec::new(), frames: Vec::new() }
    }

    fn table(&self) -> usize {
        12usize.next_multiple_of(self.shape.align.max(4))
    }

    /// Where the next frame goes: its content, after the Ethernet header, has to be aligned.
    fn next(&self) -> usize {
        let used = self.block.len().max(self.table() + 8 + 4 * (self.shape.frames + 1));
        let Shape { divisor, remainder, .. } = self.shape;
        used + (remainder + divisor - (used + ETHERNET) % divisor) % divisor
    }

    pub fn has_room(&self, frame: usize) -> bool {
        self.frames.len() < self.shape.frames && self.next() + frame < self.shape.max
    }

    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    pub fn add(&mut self, parts: &[&[u8]]) {
        let at = self.next();
        self.block.resize(at, 0);
        for part in parts {
            self.block.extend_from_slice(part);
        }
        self.frames.push((at as u16, (self.block.len() - at) as u16));
    }

    pub fn finish(&mut self) -> Vec<u8> {
        let mut block = std::mem::replace(&mut self.block, Vec::with_capacity(self.shape.max + 1));
        if block.len().is_multiple_of(self.shape.packet) {
            block.push(0);
        }
        let table = self.table();
        let mut put = |at: usize, value: u16| block[at..at + 2].copy_from_slice(&value.to_le_bytes());
        put(4, 12);
        put(6, self.sequence);
        put(10, table as u16);
        put(table + 4, (8 + 4 * (self.frames.len() + 1)) as u16);
        for (n, (at, len)) in self.frames.drain(..).enumerate() {
            put(table + 8 + 4 * n, at);
            put(table + 10 + 4 * n, len);
        }
        let len = block.len() as u16;
        block[8..10].copy_from_slice(&len.to_le_bytes());
        block[..4].copy_from_slice(b"NCMH");
        block[table..table + 4].copy_from_slice(b"NCM0");
        self.sequence = self.sequence.wrapping_add(1);
        block
    }
}

pub fn ethernet(to: &EthernetAddress, from: &EthernetAddress, kind: u16) -> [u8; ETHERNET] {
    let mut head = [0; ETHERNET];
    head[..6].copy_from_slice(to);
    head[6..12].copy_from_slice(from);
    head[12..].copy_from_slice(&kind.to_be_bytes());
    head
}

pub fn destination(
    packet: &[u8],
    subnet_broadcast: Ipv4Addr,
    peer: Option<EthernetAddress>,
) -> Option<EthernetAddress> {
    let to: [u8; 4] = packet.get(16..20)?.try_into().ok()?;
    match to {
        [224..=239, b, c, d] => Some([0x01, 0x00, 0x5e, b & 0x7f, c, d]),
        [255, 255, 255, 255] => Some(BROADCAST),
        to if Ipv4Addr::from(to) == subnet_broadcast => Some(BROADCAST),
        _ => peer,
    }
}

pub fn arp_request(ip: Ipv4Addr, from: Ipv4Addr, mac: &EthernetAddress) -> Vec<u8> {
    let mut ask = ethernet(&BROADCAST, mac, ARP).to_vec();
    ask.extend([0, 1, 8, 0, 6, 4, 0, 1]);
    ask.extend(mac);
    ask.extend(from.octets());
    ask.extend([0; 6]);
    ask.extend(ip.octets());
    ask
}

pub fn arp_reply(frame: &[u8], ip: Ipv4Addr, mac: &EthernetAddress) -> Option<Vec<u8>> {
    let ask = frame.get(ETHERNET..ETHERNET + 28)?;
    let (sender, target) = (&ask[8..18], &ask[24..28]);
    if ask[..8] != [0, 1, 8, 0, 6, 4, 0, 1] || target != ip.octets() || sender[6..] == [0; 4] {
        return None;
    }
    let mut reply = ethernet(sender[..6].try_into().ok()?, mac, ARP).to_vec();
    reply.extend([0, 1, 8, 0, 6, 4, 0, 2]);
    reply.extend(mac);
    reply.extend(ip.octets());
    reply.extend(sender);
    Some(reply)
}

/// Gives the one machine on the cable its address, without a router or DNS, so its internet stays as it was.
pub fn dhcp_reply(packet: &[u8], server: Ipv4Addr, client: Ipv4Addr, mac: &EthernetAddress) -> Option<Vec<u8>> {
    let header = (*packet.first()? as usize & 0xf) * 4;
    let udp = packet.get(header..)?;
    if packet.get(9)? != &17 || udp.get(..4)? != [0, 68, 0, 67] {
        return None;
    }
    let ask = udp.get(8..)?;
    if ask.get(236..240)? != [99, 130, 83, 99] || ask[0] != 1 {
        return None;
    }
    let (mut kind, mut wanted, mut chosen) = (0, None, None);
    let mut options = &ask[240..];
    while let [code, rest @ ..] = options {
        match code {
            0 => {
                options = rest;
                continue;
            }
            255 => break,
            _ => {}
        }
        let len = *rest.first()? as usize;
        let value = rest.get(1..1 + len)?;
        match (code, value) {
            (53, [k]) => kind = *k,
            (50, v) => wanted = Some(v),
            (54, v) => chosen = Some(v),
            _ => {}
        }
        options = &rest[1 + len..];
    }
    let renewing = &ask[12..16];
    let answer = match kind {
        1 => 2, // discover: offer
        3 if chosen.is_some_and(|c| c != server.octets()) => return None,
        3 if wanted.unwrap_or(renewing) == client.octets() => 5, // request: yes
        3 => 6,                                                  // request for another address: no
        _ => return None,
    };

    let mut reply = vec![2, 1, 6, 0];
    reply.extend(&ask[4..8]); // transaction
    reply.extend([0, 0]);
    reply.extend(&ask[10..12]); // flags
    reply.extend([0; 4]);
    reply.extend(if answer == 6 { [0; 4] } else { client.octets() });
    reply.extend(server.octets());
    reply.extend([0; 4]);
    reply.extend(&ask[28..44]); // the client's Ethernet address
    reply.extend([0; 192]);
    reply.extend([99, 130, 83, 99, 53, 1, answer, 54, 4]);
    reply.extend(server.octets());
    if answer != 6 {
        reply.extend([51, 4]);
        reply.extend(86400u32.to_be_bytes());
        reply.extend([1, 4, 255, 255, 255, 0]);
    }
    reply.push(255);
    reply.resize(reply.len().max(300), 0);

    let mut frame = ethernet(&BROADCAST, mac, IPV4).to_vec();
    let mut ip = [0u8; 20];
    ip[0] = 0x45;
    ip[2..4].copy_from_slice(&(28 + reply.len() as u16).to_be_bytes());
    ip[8] = 64;
    ip[9] = 17;
    ip[12..16].copy_from_slice(&server.octets());
    ip[16..].copy_from_slice(&[255; 4]);
    let sum: u32 = ip.as_chunks::<2>().0.iter().map(|w| u32::from(u16::from_be_bytes([w[0], w[1]]))).sum();
    let sum = (sum & 0xffff) + (sum >> 16);
    ip[10..12].copy_from_slice(&(!(((sum & 0xffff) + (sum >> 16)) as u16)).to_be_bytes());
    frame.extend(ip);
    frame.extend([0, 67, 0, 68]);
    frame.extend((8 + reply.len() as u16).to_be_bytes());
    frame.extend([0, 0]); // no UDP checksum, as IPv4 allows
    frame.extend(reply);
    Some(frame)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHAPE: Shape = Shape { max: 16384, divisor: 4, remainder: 2, align: 4, frames: 32, packet: 512 };

    #[test]
    fn blocks_survive_a_round_trip() {
        for shape in [SHAPE, Shape { divisor: 32, remainder: 0, align: 16, frames: 7, ..SHAPE }] {
            let mut packer = Packer::new(shape);
            for round in 0..200usize {
                let mut sent = Vec::new();
                while packer.has_room(1514) {
                    let frame = vec![sent.len() as u8; ETHERNET + (round * 31 + sent.len() * 7) % 1500];
                    packer.add(&[&frame[..ETHERNET], &frame[ETHERNET..]]);
                    sent.push(frame);
                }
                let block = packer.finish();
                assert!(block.len() <= shape.max && !block.len().is_multiple_of(shape.packet));
                let mut got = Vec::new();
                unpack(&block, |f| got.push(f.to_vec())).unwrap();
                assert_eq!(got, sent);
                for (n, _) in got.iter().enumerate() {
                    let at = u16_at(&block, packer.table() + 8 + 4 * n).unwrap();
                    assert_eq!((at + ETHERNET) % shape.divisor, shape.remainder % shape.divisor);
                }
                assert_eq!(u16_at(&block, 6), Some(round));
            }
        }
    }

    #[test]
    fn damaged_blocks_are_refused() {
        let mut packer = Packer::new(SHAPE);
        packer.add(&[&[9; 100]]);
        let good = packer.finish();
        for at in 0..good.len().min(60) {
            for value in [0, 1, 0x7f, 0xff] {
                let mut bad = good.clone();
                bad[at] = value;
                unpack(&bad, |_| {}); // must not panic or hang
            }
            assert_eq!(unpack(&good[..at], |_| panic!("half a frame")), None);
        }
        // A table that points at itself.
        let mut looped = good.clone();
        looped[18] = 12;
        assert_eq!(unpack(&looped, |_| {}), None);
    }

    #[test]
    fn answers_its_own_question() {
        let (here, there) = (Ipv4Addr::new(10, 77, 0, 1), Ipv4Addr::new(10, 77, 0, 2));
        let ask = arp_request(there, here, &[2; 6]);
        assert_eq!(arp_reply(&ask, here, &[4; 6]), None);
        let answer = arp_reply(&ask, there, &[4; 6]).unwrap();
        assert_eq!((&answer[..6], &answer[6..12], &answer[28..32]), (&[2; 6][..], &[4; 6][..], &there.octets()[..]));
    }

    #[test]
    fn hands_out_one_address() {
        let (server, client, mac) = (Ipv4Addr::new(10, 77, 0, 1), Ipv4Addr::new(10, 77, 0, 2), [2, 0, 0, 0, 0, 1]);
        let ask = |options: &[u8]| {
            let mut dhcp = vec![0u8; 240];
            dhcp[0] = 1;
            dhcp[4..8].copy_from_slice(b"abcd");
            dhcp[236..].copy_from_slice(&[99, 130, 83, 99]);
            dhcp.extend(options);
            let mut packet = vec![0x45, 0, 0, 0, 0, 0, 0, 0, 64, 17];
            packet.resize(20, 0);
            packet.extend([0, 68, 0, 67, 0, 0, 0, 0]);
            packet.extend(dhcp);
            dhcp_reply(&packet, server, client, &mac)
        };
        let kind = |frame: Vec<u8>| frame[ETHERNET + 28 + 242];
        assert_eq!(kind(ask(&[53, 1, 1, 255]).unwrap()), 2);
        assert_eq!(kind(ask(&[53, 1, 3, 50, 4, 10, 77, 0, 2, 255]).unwrap()), 5);
        assert_eq!(kind(ask(&[53, 1, 3, 50, 4, 192, 168, 1, 9, 255]).unwrap()), 6);
        assert_eq!(ask(&[53, 1, 3, 54, 4, 1, 1, 1, 1, 255]), None);
        assert_eq!(ask(&[53, 200]), None);
    }
}
