# reach

Let agents and people work across your machines, without sharing logins.

https://github.com/user-attachments/assets/152ac17e-d311-4ec6-9f35-0ea5925cec68

Connect a Windows PC and a Mac with a plain USB cable, from a USB-C or USB-A port on the PC, and each can run commands, copy files, use the screen and reach ports on the other, as far as the other allows. Windows' own driver cannot start the network port that an Apple silicon Mac offers on such a cable, so reach brings that link up itself whenever the cable goes in.

Without the cable it uses the local network, or a VPN such as Tailscale if both machines were on it when they were paired. The cable is an ordinary network too, so SSH, file sharing and everything else also work over it.

## Why another tool

An agent on one machine often needs the other one: to build a Mac app from the PC, or to look at a file or a window there. What already exists covers a part of that:

- **SSH** hands over the whole account unless you lock it down by hand, and has no screen and no tools for agents. It also needs a network, and a PC and a Mac don't form one over a plain USB cable.
- **[MacBridge](https://github.com/KSLengYu/MacBridge)** makes that network, from an app you start yourself, but has no commands, rights or agent tools on top.
- **[RemoHop](https://github.com/readori/RemoHop)** has rights, files, a screen and agent tools, but needs a network that already works.

reach is both halves in one small program. Plug in the cable and the other machine is there, with only the rights its owner gave. There is no account, no server and no app to open.

Something else may fit better:

- **Machines across the internet, or stricter rules for agents:** RemoHop.
- **A live screen for people:** [RustDesk](https://rustdesk.com).
- **Only a network, with Thunderbolt or USB4 on both machines and the cable:** Windows and macOS can often do that by themselves.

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
reach forward mac 3000              # the Mac's port 3000, here
reach screen mac get_desktop_state --out screen.png
```

For an agent, add it as an MCP server:

```
claude mcp add --scope user reach -- reach mcp
codex mcp add reach -- reach mcp
```

The agent gets `machines`, `run`, `job`, `read`, `write`, `edit`, `copy`, `screen` and `forward`. A command that takes long becomes a job, which goes on if the connection drops.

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

## Worth knowing

- **Screen:** needs [Cua Driver](https://cua.ai/docs/cua-driver) on the machine whose screen you use. On a Mac it also needs Accessibility and Screen Recording, once.
- **Mac permissions:** macOS asks on its own screen, once each, whether reach may use the local network, Desktop, Documents and Downloads, and a command that needs one waits for the answer. For everything at once, and for folders such as Mail, add `/Library/PrivilegedHelperTools/reach` under Full Disk Access.
- **Cable:** reach gives the Mac's USB port Microsoft's own WinUSB driver and sets up a network: the PC is 10.77.0.1 and the Mac 10.77.0.2. To turn that off, set `cable = false` in `%ProgramData%\reach\config.toml` and install again. `reach uninstall` gives the usual driver back.
- **Mac not found on the cable:** unplug it and plug it back in.
- **Speed:** most charging cables only carry USB 2, which gives about 40 MB/s. A cable marked 5 Gbps or more lets both ports run as fast as they can.
- **Network:** each machine listens on TCP port 4747 (4748 for admin) and refuses every caller whose key it does not know. Everything is encrypted with TLS 1.3. `listen` in `config.toml` limits it to one address, once you install again.
- **Moved to another network:** machines find each other by name (`<computer name>.local`) and by the addresses they had when they were paired. If that fails, pair them again with the same `--as` and `--allow`.
- **Git Bash** rewrites arguments that start with `/`. Set `MSYS_NO_PATHCONV=1` there.

## Tested on

- Windows 11 and a MacBook Air (M4) with macOS 15.7, both ways, over a USB 2 cable and over Wi-Fi. The link came back by itself after a replug and after the Mac slept or restarted, and moved to Wi-Fi when the cable stopped working. Commands and copies also worked both ways on a USB-A to USB-C cable.
- Not tried on a real machine: a PC that sleeps or restarts, Windows 10, Intel Macs, macOS 26 and faster cables.
- GitHub also runs the automated tests on Windows, macOS (Apple silicon and Intel) and Linux for every change.
- On Linux, `install` does not work yet: take `reach-linux-x86_64` from the [releases](https://github.com/Bug-Finderr/reach/releases) and keep `reach serve` running yourself.

`cargo test` pairs real instances on one machine and uses them from each other. It needs Python.

---

`vendor/wintun` is [Wintun](https://www.wintun.net) 0.14.1, unmodified, under its own licence.

Built with Claude Opus 5.6 and GPT Astra 6.3 in T3 Code.
