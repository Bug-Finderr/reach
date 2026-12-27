# reach

Let agents and people work across your machines, without sharing logins.

https://github.com/user-attachments/assets/af69871a-fc41-4450-b1dd-0e8dc75bbe35

I built reach so I could ask my coding agent on Windows, “Does this change work on my Mac?” and let it find out. I didn't want to wire several tools together or switch computers to run tests and send screenshots back.

After you [pair the machines](#pair) and [add reach to your agent](#use), that agent can copy your uncommitted changes to the Mac, build the app there and check its window with [Cua Driver](#worth-knowing). It works both ways. Each computer [decides what the other can do](#who-may-do-what).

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
reach status
reach run mac 'uname -a'
reach run mac -f '~/work/app' git status   # in a folder; several arguments run exactly as given
reach shell mac                     # a terminal
reach copy project mac:~/work/      # files or folders, only what changed
reach copy mac:~/Desktop/a.png .
reach sync project mac:~/work/project   # keeps it like the one here until you press Ctrl+C
reach search mac:~/work 'TODO' --name '*.rs'
reach forward mac 3000              # the Mac's port 3000, here
reach forward mac 3000 --reverse    # this computer's port 3000, on the Mac
reach clipboard on                  # copy on one, paste on the other
reach screen mac get_desktop_state --out screen.png
```

For an agent, add it as an MCP server:

```
claude mcp add --scope user reach -- reach mcp
codex mcp add reach -- reach mcp
```

The agent gets `machines`, `run`, `job`, `read`, `search`, `write`, `edit`, `copy`, `sync`, `screen` and `forward`. A command that takes long becomes a job, which goes on after the agent leaves.

**Unplugging the cable doesn't stop the work.** Commands, terminals, copies, forwarded ports and the screen go on where they were, over the network if both machines are on one, and over the cable again once it is back. They wait up to 10 minutes for the other machine to come back.

**`sync` goes one way.** It leaves out `.git` and what git ignores. The folder you name first wins: changes and removals there are repeated in the other one. It only removes what it brought there or found there already the same, and forgets what that was when reach restarts there.

**The clipboard** is shared between two machines once `reach clipboard on` has run on both, and only with machines that may `control` this one. It carries text and pictures up to 8K. What password managers mark as secret stays where it is. No mode asks about it.

## Who may do what

Each machine decides for itself. The levels are:

| Level | Gives |
|---|---|
| `view` | reading files and seeing the screen |
| `user` | everything the person logged in can do |
| `admin` | everything, as root or SYSTEM |

```
reach invite --as view              # when pairing
reach allow laptop user             # later
reach allow laptop                  # nothing
reach remove laptop                 # forget it
```

`allow` and `remove` also stop what that machine is running here.

Admin is a second instance with its own key and its own pairing, so user access never turns into admin access by itself. Pair it with `sudo reach --system invite`, or on Windows with `reach --system invite` in an administrator's terminal.

Your own groups go in `config.toml`, in `%LOCALAPPDATA%\reach` or `~/.config/reach`, and apply from the next request. Rights are `run`, `read`, `write`, `screen`, `control` and `forward`, and `folders` limits reading and writing. A group that can `run` commands can reach every file the person can, whatever `folders` says.

```toml
[groups.agents]
can = ["read", "write"]
folders = ["~/work"]
```

`reach.log` in the same folder has a line for each request from another machine.

## When you are asked

`reach mode` shows how much a machine asks the person in front of it, and `reach mode ask` changes it. Each machine has its own.

| Mode | Using the screen | Moving a copy from the cable to the network | Commands, changes and connections |
|---|---|---|---|
| `default` | asks, and goes ahead after 5 seconds | asks, and goes ahead after 10 seconds | doesn't ask |
| `ask` | asks, and refuses after 30 seconds | asks, and goes ahead after 10 seconds | asks, and refuses after 30 seconds |
| `bypass` | doesn't ask | doesn't ask | doesn't ask |

The screen is asked for again once nobody has used it for 10 minutes. In `ask` mode, one answer can allow everything for 15 minutes. The admin instance has a mode of its own: `reach --system mode ask`.

The edges of the screen glow while another machine uses it, in every mode. Screenshots leave the glow out, so it doesn't confuse the agent.

Only `ask` holds back a machine that may `run` commands. In the other modes such a machine could change the mode itself.

## Worth knowing

- **Screen:** needs [Cua Driver](https://cua.ai/docs/cua-driver) on the machine whose screen you use. On a Mac it also needs Accessibility and Screen Recording, once.
- **Mac permissions:** macOS asks on its own screen, once each, whether reach may use the local network, Desktop, Documents and Downloads, and a command that needs one waits for the answer. For everything at once, and for folders such as Mail, add `/Library/PrivilegedHelperTools/reach` under Full Disk Access.
- **Cable:** Windows' default driver can't start the USB network port on an Apple silicon Mac. reach uses Microsoft's WinUSB driver to bring up the link whenever you plug in the cable. The PC is 10.77.0.1 and the Mac is 10.77.0.2. To turn that off, set `cable = false` in `%ProgramData%\reach\config.toml` and install again. `reach uninstall` gives the usual driver back.
- **Mac not found on the cable:** unplug it and plug it back in.
- **Speed:** most charging cables only carry USB 2, which gives about 40 MB/s. A cable marked 5 Gbps or more lets both ports run as fast as they can.
- **Network:** each machine listens on TCP port 4747 (4748 for admin) and refuses every caller whose key it does not know. Everything is encrypted with TLS 1.3. `listen` in `config.toml` limits it to one address, once you install again.
- **Without the cable:** both machines have to be on the same network, or in the same VPN such as Tailscale (not tried). The cable needs no network.
- **Moved to another network:** machines find each other by name (`<computer name>.local`) and by the addresses they had when they last connected. If that fails, connect them with the cable once, or pair them again with the same `--as` and `--allow`.
- **Git Bash** rewrites arguments that start with `/`. Set `MSYS_NO_PATHCONV=1` there.

## Tested on

- Windows 11 and a MacBook Air (M4) with macOS 15.7 and 27.3, both ways, over a USB 2 cable and over Wi-Fi. The link came back by itself after a replug and after the Mac slept or restarted, and moved to Wi-Fi when the cable stopped working. Commands and copies also worked both ways on a USB-A to USB-C cable. That a copy and a command go on over Wi-Fi, and then over the cable again, was tried by switching the cable's network port off for a while, not yet by pulling the plug.
- Not tried on a real machine: a PC that sleeps or restarts, Windows 10, Intel Macs and faster cables.
- GitHub also runs the automated tests on Windows, macOS (Apple silicon and Intel) and Linux for every change.
- On Linux, `install` and the questions do not work yet, so `ask` mode refuses everything it would ask about: take `reach-linux-x86_64` from the [releases](https://github.com/Bug-Finderr/reach/releases) and keep `reach serve` running yourself.

`cargo test` pairs real instances on one machine and uses them from each other. It needs Python.

---

`vendor/wintun` is [Wintun](https://www.wintun.net) 0.14.1, unmodified, under its own licence.

Built with Claude Opus 5.6 and GPT Astra 6.3 in T3 Code.
