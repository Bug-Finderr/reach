# reach

Let agents and people work across your machines, without sharing logins.

Each machine can run commands, copy files, use the screen and reach ports on the other, as far as the other allows. They connect over the local network, or a VPN such as Tailscale if both machines were on it when they were paired.

## Set up

You need a current [Rust](https://rustup.rs) with its usual C compiler: Visual Studio's build tools, or `xcode-select --install`. On both machines:

```
cargo build --release
```

Put `target/release/reach` on the `PATH`, and keep it running:

```
reach serve
```

Windows asks whether other machines may connect to it: allow that. On the machine you want to use:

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
- **Network:** each machine listens on TCP port 4747 (4748 for admin) and refuses every caller whose key it does not know. Everything is encrypted with TLS 1.3. `listen` in `config.toml` limits it to one address, once you start reach again.
- **Moved to another network:** machines find each other by name (`<computer name>.local`) and by the addresses they had when they were paired. If that fails, pair them again.
- **Git Bash** rewrites arguments that start with `/`. Set `MSYS_NO_PATHCONV=1` there.
