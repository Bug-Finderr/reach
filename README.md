# reach

Let agents and people work across your machines, without sharing logins.

Connect a Windows PC and a Mac with a plain USB-C cable, and each can run commands, copy files, use the screen and reach ports on the other, as far as the other allows. Windows' own driver cannot start the network port that an Apple silicon Mac offers on such a cable, so reach brings that link up itself whenever the cable goes in.

Without the cable it uses the local network, or a VPN such as Tailscale if both machines were on it when they were paired. The cable is an ordinary network too, so SSH, file sharing and everything else also work over it.

## Set up

You need a current [Rust](https://rustup.rs) with its usual C compiler: Visual Studio's build tools, or `xcode-select --install`. On both machines:

```
cargo build --release
```

Put `target/release/reach` on the `PATH`, and keep it running:

```
reach serve
```

Windows asks whether other machines may connect to it. Allow that on public networks too, since Windows counts the cable as one. For the cable, the PC also has to keep its admin instance running (see below).

On the machine you want to use:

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

Admin is a second instance with its own key and its own pairing, so user access never turns into admin access by itself. Keep it running with `sudo reach --system serve` and pair it with `sudo reach --system invite`. On Windows, use an administrator's terminal for both, and first make the folder `%ProgramData%\reach`, readable only by administrators, since the key goes there.

Your own groups go in `config.toml`, in `%LOCALAPPDATA%\reach` or `~/.config/reach`, and apply from the next request. Rights are `run`, `read`, `write`, `screen`, `control` and `forward`, and `folders` limits reading and writing. A group that can `run` commands can reach every file the person can, whatever `folders` says.

```toml
[groups.agents]
can = ["read", "write"]
folders = ["~/work"]
```

`reach.log` in the same folder lists everything other machines asked for.

## Worth knowing

- **Screen:** needs [Cua Driver](https://cua.ai/docs/cua-driver) on the machine whose screen you use. On a Mac it also needs Accessibility and Screen Recording, once.
- **Cable:** reach gives the Mac's USB port Microsoft's own WinUSB driver and sets up a network: the PC is 10.77.0.1 and the Mac 10.77.0.2. To leave the port alone, set `cable = false` in `%ProgramData%\reach\config.toml` and start the admin instance again. After that, `reach --system release-cable` gives the usual driver back.
- **Mac not found on the cable:** unplug it and plug it back in.
- **Speed:** most charging cables only carry USB 2, which gives about 40 MB/s. A cable marked 5 Gbps or more lets both ports run as fast as they can.
- **Network:** each machine listens on TCP port 4747 (4748 for admin) and refuses every caller whose key it does not know. Everything is encrypted with TLS 1.3. `listen` in `config.toml` limits it to one address, once you start reach again.
- **Moved to another network:** machines find each other by name (`<computer name>.local`) and by the addresses they had when they were paired. If that fails, pair them again.
- **Git Bash** rewrites arguments that start with `/`. Set `MSYS_NO_PATHCONV=1` there.

---

`vendor/wintun` is [Wintun](https://www.wintun.net) 0.14.1, unmodified, under its own licence.
