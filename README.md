# reach

Let agents and people work across your machines, without sharing logins.

Connect a Windows PC and a Mac with a plain USB-C cable, and each can run commands, copy files, use the screen and reach ports on the other, as far as the other allows. Windows' own driver cannot start the network port that an Apple silicon Mac offers on such a cable, so reach brings that link up itself whenever the cable goes in.

Without the cable it uses the local network, or a VPN such as Tailscale if both machines were on it when they were paired. The cable is an ordinary network too, so SSH, file sharing and everything else also work over it.

## Set up

You need a current [Rust](https://rustup.rs) with its usual C compiler: Visual Studio's build tools, or `xcode-select --install`. On both machines:

```
cargo run --release -- install
```

It asks for an administrator, puts `reach` on the `PATH` and keeps it running from then on. On the machine you want to use:

```
reach invite
```

It prints a `reach join …` command. Run that on the other machine within 10 minutes. Add `--allow user` to it if this machine should be able to use that one too.

## Use

```
reach status
reach run mac 'uname -a'
reach run mac git status            # several arguments run exactly as given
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

Admin is a second instance with its own key and its own pairing, so user access never turns into admin access by itself. Pair it with `sudo reach --system invite` (on Windows, from an administrator's terminal).

Your own groups go in `config.toml`, in `%LOCALAPPDATA%\reach` or `~/.config/reach`, and apply from the next request. Rights are `run`, `read`, `write`, `screen`, `control` and `forward`, and `folders` limits reading and writing. A group that can `run` commands can reach every file the person can, whatever `folders` says.

```toml
[groups.agents]
can = ["read", "write"]
folders = ["~/work"]
```

`reach.log` in the same folder lists everything other machines asked for.

## Worth knowing

- **Screen:** needs [Cua Driver](https://cua.ai/docs/cua-driver) on the machine whose screen you use. On a Mac it also needs Accessibility and Screen Recording, once.
- **Mac permissions:** macOS asks once whether reach may use the local network. For folders such as Mail, add `/Library/PrivilegedHelperTools/reach` under Full Disk Access.
- **Cable:** reach gives the Mac's USB port Microsoft's own WinUSB driver and sets up a network: the PC is 10.77.0.1 and the Mac 10.77.0.2. To leave the port alone, set `cable = false` in `%ProgramData%\reach\config.toml` and install again. `reach uninstall` gives the usual driver back.
- **Mac not found on the cable:** unplug it and plug it back in.
- **Speed:** most charging cables only carry USB 2, which gives about 40 MB/s. A cable marked 5 Gbps or more lets both ports run as fast as they can.
- **Network:** each machine listens on TCP port 4747 (4748 for admin) and refuses every caller whose key it does not know. Everything is encrypted with TLS 1.3. `listen` in `config.toml` limits it to one address, once you install again.
- **Moved to another network:** machines find each other by name (`<computer name>.local`) and by the addresses they had when they were paired. If that fails, pair them again.
- **Git Bash** rewrites arguments that start with `/`. Set `MSYS_NO_PATHCONV=1` there.

## Tested on

- Windows 11 and a MacBook Air (M4) with macOS 15.7, both ways, over a USB 2 cable and over Wi-Fi.
- Not tested: Windows 10, Intel Macs, macOS 26 and faster cables.
- Linux passes the automated tests in a container. `install` does not support it, so keep `reach serve` running yourself.

`cargo test` pairs real instances on one machine and uses them from each other. It needs Python.

## Something else may fit better

- **Only the network over the cable:** [MacBridge](https://github.com/KSLengYu/MacBridge). If both machines and the cable have Thunderbolt or USB4, the systems can often do it by themselves.
- **No cable, and stricter rules for agents:** [RemoHop](https://github.com/readori/RemoHop), which also works over the internet.
- **A live screen for people:** [RustDesk](https://rustdesk.com).

---

`vendor/wintun` is [Wintun](https://www.wintun.net) 0.14.1, unmodified, under its own licence.

Built with Claude Opus 5.6 and GPT Astra 6.3 in T3 Code.
