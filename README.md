# reach

Let agents and people work across your machines, without sharing logins.

https://github.com/user-attachments/assets/af69871a-fc41-4450-b1dd-0e8dc75bbe35

I built reach so I could ask my coding agent on Windows, “Does this change work on my Mac?” and let it find out. I didn't want to wire several tools together or switch computers to run tests and send screenshots back.

After you [pair the machines](#pair) and [add reach to your agent](#use), that agent can copy your uncommitted changes to the Mac, build the app there and check its window with [Cua Driver](USAGE.md#use-the-screen). It works both ways. Each computer [decides what the other can do](USAGE.md#who-may-do-what).

Connect a Mac with Apple silicon to a USB-A or USB-C port on your Windows PC with a plain USB data cable. reach turns the cable into a network, even without Wi-Fi. SSH and file sharing work over it too. You can also use reach over your local network or a VPN.

## Why another tool

**Why not Tailscale?** If you just need a private network between your devices, [Tailscale](https://tailscale.com/docs/concepts/what-is-tailscale) may be enough. It also offers [Tailscale SSH](https://tailscale.com/docs/features/tailscale-ssh) on supported hosts and [Taildrop](https://tailscale.com/docs/features/taildrop) for sending files between your own devices.

Already using Tailscale? Pair the machines in reach while both are on Tailscale. Your agent gets the same tools for commands, files, screen control and port forwarding over that connection as it does over USB.

Other tools may fit better depending on what you need.

- **SSH** may be all you need for a shell and file transfers on an existing network. Controlling the desktop takes another tool.
- **[MacBridge](https://github.com/KSLengYu/MacBridge)** sets up a USB network between Windows and macOS for use with your existing tools.
- **[RemoHop](https://github.com/readori/RemoHop)** offers remote desktop access over the internet and agent tools with permissions that can expire.
- **[RustDesk](https://rustdesk.com)** is a good fit if you want to see and control the desktop yourself.
- **Thunderbolt or USB4** can give you a direct network without extra software if both machines and the cable support it.

reach combines the USB connection and the agent tools without requiring an account or a separate server.

## Install

On the PC, in a terminal:

```
curl.exe -fLO https://github.com/Bug-Finderr/reach/releases/latest/download/reach.exe
.\reach.exe install
```

On the Mac:

```
curl -fLo reach https://github.com/Bug-Finderr/reach/releases/latest/download/reach-macos-$(uname -m)
chmod +x reach && ./reach install
```

It asks for an administrator, puts `reach` on the `PATH` and keeps it running from then on. Open a new terminal to use it. The same commands update it, and `reach uninstall` removes it.

The files have no paid signature, so a browser download brings up a warning that these commands avoid. `gh attestation verify reach.exe --repo Bug-Finderr/reach` shows that GitHub built the file from this code. To build it yourself, run `cargo run --release -- install`.

## Pair

On the machine you want to use:

```
reach invite
```

It prints a `reach join …` command. Run that on the other machine within 10 minutes. Add `--allow user` to it if this machine should be able to use that one too.

Each machine goes by its computer name. `reach status` shows it, and `reach rename <name> mac` gives it a shorter one here.

## Use

```
reach run mac 'uname -a'
reach copy project mac:~/work/
reach sync project mac:~/work/project   # keeps it like the one here
reach clipboard on                      # on both, each allowed to use the other
reach files on                          # your other machines show up in File Explorer or Finder
```

For an agent, on the machine where it works:

```
claude mcp add --scope user reach -- reach mcp
codex mcp add reach -- reach mcp
```

The [usage guide](USAGE.md) covers every command and agent tool, [what happens when you unplug](USAGE.md#unplugging-and-networks) and [when reach asks you first](USAGE.md#when-you-are-asked).

## Tested on

- Windows 11 and a MacBook Air (M4) with macOS 15.7 and 27.3, both ways, over a USB 2 cable and over Wi-Fi. The link came back by itself after a replug and after the Mac slept or restarted, and moved to Wi-Fi when the cable stopped working. Commands and copies also worked both ways on a USB-A to USB-C cable. That a copy and a command go on over Wi-Fi, and then over the cable again, was tried by switching the cable's network port off for a while, not yet by pulling the plug.
- Not tried on a real machine: a VPN, a PC that sleeps or restarts, Windows 10, Intel Macs and faster cables.
- GitHub also runs the automated tests on Windows, macOS (Apple silicon and Intel) and Linux for every change.
- On Linux, `install` and the questions do not work yet, so `ask` mode refuses everything it would ask about: take `reach-linux-x86_64` from the [releases](https://github.com/Bug-Finderr/reach/releases) and keep `reach serve` running yourself.

`cargo test` pairs real instances on one machine and uses them from each other. It needs Python.

---

`vendor/wintun` is [Wintun](https://www.wintun.net) 0.14.1, unmodified, under its own licence.

Built with Claude Opus 5.6 and GPT Astra 6.3 in T3 Code.
