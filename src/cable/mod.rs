//! A network link to a Mac on a plain USB-C cable. Windows' own driver cannot start the Mac's USB network port, because
//! it lacks an endpoint that driver insists on, so this talks to it through WinUSB and joins it to a Wintun adapter.

mod driver;
mod frames;

use std::{
    collections::VecDeque,
    net::Ipv4Addr,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use nusb::{
    Endpoint, Interface, MaybeFuture,
    transfer::{Buffer, Bulk, ControlIn, ControlOut, ControlType, In, Out, Recipient},
};
use windows_sys::Win32::System::Threading::WaitForSingleObject;
use wintun_bindings::{Adapter, Session};

use crate::config::Scope;
use frames::{ARP, ETHERNET, EthernetAddress, IPV4, Packer, Shape};

pub use driver::release;

const PC_IP: Ipv4Addr = Ipv4Addr::new(10, 77, 0, 1);
const MAC_IP: Ipv4Addr = Ipv4Addr::new(10, 77, 0, 2);
const BROADCAST_IP: Ipv4Addr = Ipv4Addr::new(10, 77, 0, 255);
/// No spaces: the library that sets its address does not quote the name.
const ADAPTER: &str = "reach-cable";
/// Always the same, so that Windows sees the same network every time.
const ADAPTER_ID: u128 = 0x5d1c_9a3e_77b0_4c7f_a1d2_7265_6163_6831;
const APPLE: u16 = 0x05ac;
const MAC_PRODUCTS: [u16; 3] = [0x1902, 0x1903, 0x1905];
const MTU: usize = 1500;
/// Bytes to keep asked for, so the Mac never waits for this side.
const READ_AHEAD: usize = 4 << 20;
/// Blocks on their way to the Mac. More of them would only add delay.
const WRITES: usize = 16;
const TIMEOUT: Duration = Duration::from_secs(2);

// Requests of the USB NCM standard.
const GET_NTB_PARAMETERS: u8 = 0x80;
const SET_NTB_FORMAT: u8 = 0x84;
const SET_NTB_INPUT_SIZE: u8 = 0x86;
const SET_MAX_DATAGRAM_SIZE: u8 = 0x88;
const SET_CRC_MODE: u8 = 0x8a;
const SET_ETHERNET_PACKET_FILTER: u8 = 0x43;

pub fn run(scope: Scope) {
    let mut adapter = None;
    let mut last_problem = String::new();
    loop {
        let problem = join(scope, &mut adapter).map_or_else(|e| format!("{e:#}"), |()| String::new());
        if !problem.is_empty() && problem != last_problem {
            scope.log(&format!("cable: {problem}"));
        }
        last_problem = problem;
        std::thread::sleep(Duration::from_secs(1));
    }
}

fn join(scope: Scope, adapter: &mut Option<Arc<Adapter>>) -> Result<()> {
    let is_mac = |d: &nusb::DeviceInfo| {
        d.vendor_id() == APPLE && (MAC_PRODUCTS.contains(&d.product_id()) || d.product_string() == Some("Mac"))
    };
    let Some(mac) = nusb::list_devices().wait().context("cannot look for USB devices")?.find(is_mac) else {
        return Ok(());
    };
    let folder = scope.dir()?;
    if !mac.driver().is_some_and(|d| d.eq_ignore_ascii_case("winusb")) {
        let id = mac.instance_id().to_str().context("the Mac has an odd device name")?;
        if driver::bind(id, &folder).context("cannot set up the Mac's USB port")? {
            bail!("Windows wants a restart to finish setting up the Mac's USB port");
        }
        scope.log("cable: gave the Mac's USB port Microsoft's WinUSB driver");
        return Ok(()); // the device comes back under its new driver
    }
    let device = mac.open().wait().context("cannot open the Mac's USB port: another program may be using it")?;
    let control = device.claim_interface(0).wait().context("another program is using the Mac's USB port")?;
    let data = device.claim_interface(1).wait()?;
    let link = Link::set_up(&device, &control, &data).context("the Mac's USB port did not start")?;
    let adapter = match adapter {
        Some(adapter) => adapter,
        None => adapter.insert(new_adapter(&folder)?),
    };
    adapter.set_mtu(MTU)?;
    let session = adapter.start_session(wintun_bindings::MAX_RING_CAPACITY)?;
    let speed = device.speed().map_or("unknown speed".into(), |s| format!("{s:?} speed"));
    scope.log(&format!("cable: connected at {speed}"));
    let ended = link.carry(&data, &session);
    let _ = data.set_alt_setting(0).wait();
    ended
}

fn new_adapter(folder: &Path) -> Result<Arc<Adapter>> {
    let file = folder.join("wintun.dll");
    let ours = include_bytes!("../../vendor/wintun/wintun.dll");
    if std::fs::read(&file).ok().as_deref() != Some(ours) {
        std::fs::write(&file, ours).with_context(|| format!("cannot write {}", file.display()))?;
    }
    let wintun = unsafe { wintun_bindings::load_from_path(&file) }?;
    let adapter =
        Adapter::create(&wintun, ADAPTER, "reach", Some(ADAPTER_ID)).context("cannot create the network adapter")?;
    adapter.set_network_addresses_tuple(PC_IP.into(), Ipv4Addr::new(255, 255, 255, 0).into(), None)?;
    Ok(adapter)
}

struct Link {
    shape: Shape,
    /// Size of one read: exactly what the Mac was told to send at most.
    read: usize,
    /// The address the Mac expects this side to use.
    us: EthernetAddress,
    input: u8,
    output: u8,
}

impl Link {
    /// The order matters: choosing setting 0 resets the port, and the format is only accepted before setting 1.
    fn set_up(device: &nusb::Device, control: &Interface, data: &Interface) -> Result<Link> {
        let ask = |request, length| {
            let (control_type, recipient) = (ControlType::Class, Recipient::Interface);
            control
                .control_in(ControlIn { control_type, recipient, request, value: 0, index: 0, length }, TIMEOUT)
                .wait()
        };
        let tell = |request, value, data: &[u8]| {
            let (control_type, recipient) = (ControlType::Class, Recipient::Interface);
            control.control_out(ControlOut { control_type, recipient, request, value, index: 0, data }, TIMEOUT).wait()
        };
        data.set_alt_setting(1).wait()?;
        data.set_alt_setting(0).wait()?;
        let limits = ask(GET_NTB_PARAMETERS, 28).context("reading its limits")?;
        if limits.len() < 28 {
            bail!("its limits are incomplete");
        }
        let short = |at: usize| usize::from(u16::from_le_bytes([limits[at], limits[at + 1]]));
        let long = |at: usize| u32::from_le_bytes(limits[at..at + 4].try_into().unwrap()) as usize;
        if short(2) & 2 != 0 {
            tell(SET_NTB_FORMAT, 0, &[]).context("choosing the format")?;
        }
        let read = long(4).min(64512) / 1024 * 1024;
        let max = long(16).min(65535).saturating_sub(1);
        if read < 4096 || max < 4096 {
            bail!("it wants blocks of only {} and {} bytes", long(4), long(16));
        }
        tell(SET_NTB_INPUT_SIZE, 0, &(read as u32).to_le_bytes()).context("choosing the block size")?;
        // Optional for the Mac, so a refusal changes nothing.
        let _ = tell(SET_CRC_MODE, 0, &[]);
        let _ = tell(SET_MAX_DATAGRAM_SIZE, 0, &((MTU + ETHERNET) as u16).to_le_bytes());
        std::thread::sleep(Duration::from_millis(20));
        data.set_alt_setting(1).wait()?;
        let _ = tell(SET_ETHERNET_PACKET_FILTER, 0x0e, &[]); // everything addressed to us, to groups or to everyone

        let config = device.active_configuration()?;
        let endpoints: Vec<_> = config
            .interface_alt_settings()
            .filter(|i| i.interface_number() == 1 && i.alternate_setting() == 1)
            .flat_map(|i| i.endpoints().map(|e| (e.address(), e.max_packet_size())).collect::<Vec<_>>())
            .collect();
        let find = |input: bool| endpoints.iter().find(|(a, _)| (a & 0x80 != 0) == input).copied();
        let ((input, _), (output, packet)) = find(true).zip(find(false)).context("it has no data channels")?;
        let (mut divisor, mut remainder) = (short(20), short(22));
        if !divisor.is_power_of_two() || divisor < 4 || remainder >= divisor {
            (divisor, remainder) = (4, 0);
        }
        let align = short(24);
        let shape = Shape {
            max,
            divisor,
            remainder,
            align: if align.is_power_of_two() { align } else { 4 },
            frames: match short(26) {
                0 => 40,
                most => most.min(40),
            },
            packet,
        };
        let us = own_address(device).unwrap_or([0x02, 0x72, 0x65, 0x61, 0x63, 0x68]);
        Ok(Link { shape, read, us, input, output })
    }

    fn carry(&self, data: &Interface, session: &Arc<Session>) -> Result<()> {
        let mut input = data.endpoint::<Bulk, In>(self.input)?;
        let mut output = data.endpoint::<Bulk, Out>(self.output)?;
        let shared = Shared::default();
        std::thread::scope(|scope| {
            let sending = scope.spawn(|| {
                let sent = self.send(&mut output, session, &shared);
                shared.stop.store(true, Ordering::Relaxed);
                output.cancel_all();
                while output.pending() > 0 && output.wait_next_complete(TIMEOUT).is_some() {}
                sent
            });
            let received = self.receive(&mut input, session, &shared);
            shared.stop.store(true, Ordering::Relaxed);
            input.cancel_all();
            while input.pending() > 0 && input.wait_next_complete(TIMEOUT).is_some() {}
            received.and(sending.join().unwrap())
        })
    }

    fn receive(&self, input: &mut Endpoint<Bulk, In>, session: &Arc<Session>, shared: &Shared) -> Result<()> {
        for _ in 0..(READ_AHEAD / self.read) {
            input.submit(Buffer::new(self.read));
        }
        let mut damaged = 0u32;
        while !shared.stop.load(Ordering::Relaxed) {
            let Some(done) = input.wait_next_complete(Duration::from_secs(1)) else { continue };
            done.status.context("the Mac was unplugged")?;
            let mut buffer = done.buffer;
            if !buffer.is_empty() {
                let sound = frames::unpack(&buffer, |frame| self.take(frame, session, shared)).is_some();
                damaged = if sound { 0 } else { damaged + 1 };
                if damaged == 100 {
                    bail!("too much damaged data from the Mac");
                }
            }
            buffer.clear();
            buffer.set_requested_len(self.read);
            input.submit(buffer);
        }
        Ok(())
    }

    fn take(&self, frame: &[u8], session: &Arc<Session>, shared: &Shared) {
        let from: EthernetAddress = frame[6..12].try_into().unwrap();
        if from[0] & 1 == 0 {
            *shared.peer.lock().unwrap() = Some(from);
        }
        let packet = &frame[ETHERNET..];
        let reply = match u16::from_be_bytes([frame[12], frame[13]]) {
            ARP => frames::arp_reply(frame, PC_IP, &self.us),
            IPV4 => match frames::dhcp_reply(packet, PC_IP, MAC_IP, &self.us) {
                None => {
                    // Without the padding that short Ethernet frames carry. A full ring drops packets, like any network.
                    let len = packet.get(2..4).map_or(0, |l| usize::from(u16::from_be_bytes([l[0], l[1]])));
                    if let Some(packet) = packet.get(..len).filter(|p| p.len() >= 20)
                        && let Ok(mut slot) = session.allocate_send_packet(len as u16)
                    {
                        slot.bytes_mut().copy_from_slice(packet);
                        session.send_packet(slot);
                    }
                    None
                }
                reply => reply,
            },
            _ => None,
        };
        if let Some(reply) = reply {
            let mut replies = shared.replies.lock().unwrap();
            if replies.len() < 64 {
                replies.push_back(reply);
            }
        }
    }

    fn send(&self, output: &mut Endpoint<Bulk, Out>, session: &Arc<Session>, shared: &Shared) -> Result<()> {
        let mut packer = Packer::new(self.shape);
        let ready = session.get_read_wait_event()?.0;
        let mut asked: Option<Instant> = None;
        while !shared.stop.load(Ordering::Relaxed) {
            let peer = *shared.peer.lock().unwrap();
            // After a restart here, the Mac sees no change and may not say anything by itself.
            if peer.is_none() && asked.is_none_or(|at| at.elapsed() > Duration::from_millis(900)) {
                packer.add(&[&frames::arp_request(MAC_IP, PC_IP, &self.us)]);
                asked = Some(Instant::now());
            }
            {
                let mut replies = shared.replies.lock().unwrap();
                while let Some(reply) = replies.pop_front_if(|r| packer.has_room(r.len())) {
                    packer.add(&[&reply]);
                }
            }
            while packer.has_room(MTU + ETHERNET)
                && let Some(packet) = session.try_receive()?
            {
                let bytes = packet.bytes();
                let to = frames::destination(bytes, BROADCAST_IP, peer);
                // IPv6 stays off the cable: one address each is all it needs.
                let Some(to) = to.filter(|_| bytes[0] >> 4 == 4 && bytes.len() <= MTU) else { continue };
                packer.add(&[&frames::ethernet(&to, &self.us, IPV4), bytes]);
            }
            if packer.is_empty() {
                // Not longer, because replies and the end of the link do not wake it.
                unsafe { WaitForSingleObject(ready, 50) };
                continue;
            }
            while output.pending() > 0 {
                let full = output.pending() >= WRITES;
                match output.wait_next_complete(if full { TIMEOUT * 2 } else { Duration::ZERO }) {
                    Some(done) => done.status.context("the Mac was unplugged")?,
                    None if full => bail!("the Mac stopped listening"),
                    None => break,
                }
            }
            output.submit(packer.finish().into());
        }
        Ok(())
    }
}

#[derive(Default)]
struct Shared {
    peer: Mutex<Option<EthernetAddress>>,
    replies: Mutex<VecDeque<Vec<u8>>>,
    stop: AtomicBool,
}

/// The Ethernet address the Mac set aside for this side, from the network description in its USB descriptor.
fn own_address(device: &nusb::Device) -> Option<EthernetAddress> {
    let config = device.active_configuration().ok()?;
    let control = config.interface_alt_settings().find(|i| i.interface_number() == 0)?;
    // An Ethernet description (kind 0x24, 0x0f) holds the number of the text with the address.
    let index = control.descriptors().find(|d| d.len() >= 4 && d[1] == 0x24 && d[2] == 0x0f).map(|d| d[3])?;
    let text = device.get_string_descriptor(index.try_into().ok()?, 0x0409, TIMEOUT).wait().ok()?;
    let bytes = data_encoding::HEXUPPER_PERMISSIVE.decode(text.as_bytes()).ok()?;
    bytes.try_into().ok()
}
