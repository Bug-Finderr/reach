# Using reach

```
reach status
reach run mac -f '~/work/app' git status
reach copy mac:~/Desktop/a.png .
```

Replace `mac` with a name from `reach status`. If the list is empty, [pair the machines](README.md#pair) first.

- [Commands and terminals](#commands-and-terminals) · [Copy](#copy-files-and-folders) · [Sync](#keep-a-folder-up-to-date) · [Search](#find-files-and-text)
- [Ports](#forward-a-port) · [Clipboard](#share-the-clipboard) · [File Explorer and Finder](#open-files-in-file-explorer-or-finder) · [Screen](#use-the-screen) · [Agent tools and jobs](#use-reach-with-an-agent)
- [Unplugging and networks](#unplugging-and-networks) · [Who may do what](#who-may-do-what) · [When you are asked](#when-you-are-asked) · [What macOS asks](#what-macos-asks)
- [Admin](#the-admin-instance) · [Settings](#settings) · [Log](#the-log) · [Update or remove](#update-or-remove-reach) · [Linux](#linux) · [Common problems](#common-problems)

`reach help` lists the commands and `reach run --help` explains one. The option [`--system`](#the-admin-instance) goes with every command and selects the admin instance here.

## Commands and terminals

```
reach run mac --folder '~/work/app' 'git status && git diff'
reach run mac -s bash 'echo "$HOME"'
reach run mac -f '~/work/app' git log -1
reach shell mac
```

With one argument, `run` gives the whole line to the other machine's shell. With several, it starts the program with those arguments exactly as given. Put reach's options before the command.

- `-f`, `--folder` sets the working folder. The default is the home folder.
- `-s`, `--shell` chooses a shell for a single line. Windows uses `pwsh` if it's on the PATH, otherwise `powershell`. macOS and Linux use `$SHELL` or `/bin/sh`.
- You can name `pwsh`, `powershell`, `bash`, `zsh`, `sh`, `fish`, `dash`, `ksh` or, on Windows, `cmd`. On Windows, `bash` uses Git Bash if it's in `C:\Program Files\Git\bin`.

`run` passes your input to the command, prints its output and errors, and returns its exit code. For an interactive terminal, use `shell`. It opens in the home folder and follows the size of your terminal.

## Copy files and folders

```
reach copy app mac:~/work/
reach copy mac:~/Desktop/a.png preview.png
reach copy report.txt 'pc:C:\Users\Sam\Documents\report.txt'
```

Write one side as `machine:path`. A relative path there starts at home. Here it starts in the current folder. You can use `~` for home on either side.

An existing folder or a final slash means “put it inside”. The first command writes to `~/work/app`. Otherwise the second path gives the copy its name, as with `preview.png`.

`copy` includes hidden files, `.git` and files git ignores. It leaves extra files at the destination alone. It skips files with the same size and modification time, down to the millisecond. Between Unix systems it checks permissions too.

A file replaces the old one only when it's complete. If some files fail, reach lists the problems and returns exit code 1. Fix them and run the same copy again.

## Keep a folder up to date

```
reach sync project mac:~/work/project
```

Name a folder here first and the exact folder there second, **without a final slash**. Leave the command running until you press Ctrl+C. It skips `.git` and what git ignores.

**Changes go one way.** Edit here. The next sync can overwrite edits there. Removing a file here also removes it there if reach copied it or found it there already up to date. A folder stays if it still has something else in it.

The receiving instance remembers those files for this pair of folders until it restarts. After a restart it can no longer tell which old files to remove.

## Find files and text

```
reach search mac:~/work --name '*.rs'
reach search mac:~/work 'TODO|FIXME'
reach search mac:~/work 'TODO' -n '*.rs'
```

Give a name pattern (`-n`, `--name`), a regular expression to look for in files, or both. Names ignore case. Lowercase text also matches uppercase. Use an uppercase letter to match case.

Search skips hidden files and what git ignores. It shows matching line numbers, cuts long lines at 300 bytes and stops after about 200 matches.

## Forward a port

```
reach forward mac 3000
reach forward mac 8080:3000
reach forward mac 8080:host:3000
reach forward mac 3000 --reverse
```

The first command brings the Mac's port 3000 here. Open the address reach prints. It tries `127.0.0.1:3000` first and picks a free port if 3000 is busy.

In `8080:3000`, 8080 is the port to open and 3000 is where it leads. If you specify 8080 and it's taken, reach tells you. In `8080:host:3000`, replace `host` with a name or address the Mac can reach. It defaults to `127.0.0.1`.

`-r` or `--reverse` opens the port on the Mac and connects from here. Either way, only programs on the machine where the port opens can use it. Press Ctrl+C to stop forwarding TCP connections.

## Share the clipboard

```
reach clipboard on
```

Run it on both machines, as yourself, on Windows or macOS. Each machine must give the other [`control`](#who-may-do-what). Run `reach clipboard` to see the setting or `reach clipboard off` to stop sharing. It starts off.

Copy text or a picture on one and paste it on the other. Pictures can be about 8K (128 MiB of pixels). Files and anything a password manager marks as secret stay here. No mode asks before sharing.

## Open files in File Explorer or Finder

```
reach files on
```

Run it as yourself where you want to see the other machines. Each one that lets you [`read`](#who-may-do-what) becomes a network drive with its name: under This PC in File Explorer, under Locations in Finder. Open, edit, copy, rename and delete there as usual. Changing anything also needs `write`. Machines whose name ends in `-admin` are left out. Run `reach files` to see the setting or `reach files off` to remove the drives. It starts off. File Explorer needs Windows 11 24H2 or later.

If you may read everything, the drive shows what that machine has: the disks `C`, `D` and so on of a PC, or the top folders of a Mac or Linux. A PC's own network drives are left out, and what a Mac shows of other machines can't be opened. Otherwise the drive has the folders of your groups.

- **Deleting is final.** Nothing goes to the Recycle Bin or the Trash. A delete that isn't allowed looks as if it worked, but the file is still there and comes back with a refresh.
- **Hidden there is hidden here.** This covers the system folders of a PC or Mac, such as `$Recycle.Bin` and `bin`. On a Mac or Linux, names with a dot are hidden at the top and in the home folder, and Finder's `.DS_Store` files everywhere. Turn on hidden items to see them. File Explorer still leaves out the system folders, but opens them if you type the name in the address bar, such as `Volumes`, where a Mac's other disks are. `xcopy` and a `*` in PowerShell skip what is hidden, and `Remove-Item` needs `-Force` for it.
- **Many small files** are much faster with [`reach copy`](#copy-files-and-folders). Over a USB 2 cable, big files are as fast here.
- **When the cable or the other machine goes away**, a copy goes on over whatever comes back within about 15 seconds, without asking. After that programs get an error. File Explorer works again once the machine is back. On a Mac the drive disappears until then.
- **Links** open what they lead to. One that leads to nothing, out of your folders or back to a folder it is in looks empty. What is behind a link can only be deleted in its real folder, so deleting a folder never takes what its links lead to.
- **A new file on the other machine** can take 10 seconds to show on Windows.
- **The same file on two machines.** Nobody is warned when both change it at once.
- **Names** with any of `" * / : < > ? \ |` in them, or a dot or space at the end, are missing from the drive. So are the `Icon` file of a Mac folder and, on Windows, names like `con` or `aux`. A folder that holds one can only be deleted on its own machine, even if it looks empty here. When a Mac puts such a name on the drive, the other machine gets another character in its place, so use `reach copy` for those.
- **If you may write in some folders only**, you can't move or rename links there, or folders with links in them.
- **`.DS_Store` and `Thumbs.db`** from Finder and File Explorer are thrown away.
- **On a Windows disk with exFAT or FAT32**, a deletion leaves a hidden `.smb-deleted` folder.
- **Free space** is that of a Mac's or Linux machine's main disk. Something bigger that should go to another disk there needs `reach copy`.
- **Programs that run as administrator** on Windows don't see the drives. Copy an installer here first.
- **After you eject a drive**, `reach files off` and `reach files on` bring it back.

## Use the screen

```
reach screen mac
reach screen mac help '{"tool":"get_desktop_state"}'
reach screen mac get_desktop_state --out screen.png
```

Install [Cua Driver](https://cua.ai/docs/cua-driver) on the machine whose screen you want to use. On a Mac, give it Accessibility and Screen Recording access once. On Windows, use the usual instance for this, not the `-admin` one.

The first command lists the driver's tools. The second shows what one takes. Give the tool name followed by its arguments as JSON, or leave them out for `{}`. In Windows PowerShell 5.1, put `\` before each inner quote: `'{\"tool\":\"get_desktop_state\"}'`. Use `-o` or `--out` to save a returned picture here. If the tool returns no picture, that option gives an error.

The right [`screen`](#who-may-do-what) allows only the tools that look. Mouse and keyboard actions need `control`, and so does saving a picture on the other machine.

On Windows and macOS the edges of the screen glow in every mode while another machine uses it. The glow fades about 20 seconds after the last use. Screenshots leave it out.

## Use reach with an agent

[Add reach](README.md#use) to Claude Code or Codex. Another MCP client has to start `reach mcp` and talk over standard input and output.

> Sync my project to the Mac, run the tests there and show me the output.

Start with `machines`. It takes no arguments and shows the same information as `reach status`. Here's how an agent could continue. Use the job number and byte position that `run` returns.

```text
sync  {"from":"project","to":"mac:~/work/project"}
run   {"machine":"mac","folder":"~/work/project","command":"cargo test","wait":0}
job   {"machine":"mac","job":3,"from":0}
```

Give `copy` and `sync` the same `from` and `to` paths as on the command line. **The agent's `sync` runs once per call.** Call it after local changes and before using them there.

The other tools take `machine` separately. Give paths like `~/work/project` without the machine name.

| Tool | What to give it |
|---|---|
| `run` | A single shell line in `command`. Set `folder`, `shell` or `wait` if needed. Jobs take no keyboard input. |
| `job` | Just `machine` lists jobs started from here. Give a `job` number to follow one, `from` to continue from a byte position, or `stop: true` to stop it. |
| `read` | A `path` to list a folder, see a picture or read text. For text, `from` starts at byte 0 and `max` defaults to 48,000 bytes. Use the next position in the reply to read on. |
| `search` | A folder in `path`, plus `text`, `name` or both, as in [search](#find-files-and-text). |
| `write` | A `path` and text in `content`. Creates missing folders and replaces the file. Set `append: true` to add to the end. |
| `edit` | A `path`, the exact `old` text and its replacement `new`. The text must occur once. Give more surrounding text or set `all: true` to replace every match. |
| `screen` | Leave out `tool` to list tools. Use `"tool":"help","arguments":{"tool":"get_window_state"}` for help. For actions, keep the same `session` in `arguments` and call `get_window_state` before clicking in a window. |
| `forward` | The destination `port` (1 to 65535). Set `host`, `local_port` (the port to open) or `reverse: true` as needed. It stays open until the MCP session ends. |

### Jobs and limits

`run` and `job` wait up to 60 seconds by default. Set `wait` in seconds, up to 3600, or use 0 to return at once. If the command is still running, it keeps going even if the agent leaves or its machine disconnects. Another session on the same machine can follow it.

reach keeps the last 4 MiB of output per job. When there are more than 100 jobs, it drops older finished jobs as new ones start. Long command and search replies show the start and end with a note about the missing middle.

`read` shows PNG, JPEG, GIF and WebP pictures up to 8 MiB. For larger pictures and other binary files, use `copy`. Text reads and writes are limited to 32 MiB each. `edit` works on UTF-8 files up to 32 MiB.

## Unplugging and networks

```
reach status
```

Look for `via` beside the machine. On the cable the PC is `10.77.0.1` and the Mac is `10.77.0.2`. The cable works on its own. Without it, both machines need the same network or the same VPN, such as Tailscale.

If you unplug, commands, terminals, copies, sync, forwarded ports and the screen can continue where they left off over the network. They move back to the cable when it returns. If there's no way through, reach waits up to 10 minutes for the other machine. For copies and sync, [you can choose to wait for the cable](#when-you-are-asked).

reach remembers the addresses from pairing and the last connection. It also tries `<computer name>.local`. Each connection uses TLS 1.3. Apart from pairing with a valid code, reach refuses machines whose keys it doesn't know.

Windows' usual driver can't start the USB network port on an Apple silicon Mac. The Windows admin instance uses Microsoft's WinUSB driver to bring up the link whenever you plug in. Most charging cables only carry USB 2, about 40 MB/s. A cable marked 5 Gbps or more lets both ports run as fast as they can.

## Who may do what

```
reach invite --as view
reach join <code> --allow user
```

Run the first on the Mac and the second on the PC with the code from the Mac. The PC can read files and see the Mac's screen. The Mac can work as you on the PC.

The [10-minute code](README.md#pair) works once. `--as` sets what the joining machine may do here. It defaults to `user` or, for the admin instance, `admin`. `--allow` sets what the inviting machine may do on the joining machine. Leave it out to give nothing back. For several [groups](#make-your-own-group), use commas, as in `--as view,agents` or `--allow view,agents`.

| Built-in group | What it gives |
|---|---|
| `view` | Read files and see the screen. |
| `user` | Everything the person logged in can do, on the usual instance. |
| `admin` | Everything as root or SYSTEM, on the [admin instance](#the-admin-instance). |

```
reach status
reach rename laptop work-pc
reach allow work-pc user
reach allow work-pc view agents
reach allow work-pc
reach remove work-pc
```

`status` shows this machine's name, mode and whether it shares the clipboard. For each machine that answers, it shows the system, account, address, round-trip time and what you may do there. It also lists the groups you've given each machine here.

`rename` changes the name you use here. If a name is taken, reach adds `-2`, `-3` and so on. Use the name it prints.

`allow` replaces the groups. Separate them with spaces or give none to keep the pairing without giving access. `remove` forgets the machine here. Both commands close connections, stop what that machine is running here and clear remembered answers. Pairing again also starts over with the new rights.

### Make your own group

Add this to [`config.toml`](#settings) on the machine with the files.

```toml
[groups.agents]
can = ["read", "write"]
folders = ["~/work"]
```

Then run `reach allow laptop agents`. The laptop can read and change files under `~/work`. Use existing folders. Leave out `folders` or set it to `[]` for all folders. A machine gets the rights of all its groups together.

| Right | What it allows |
|---|---|
| `read` | List, read, search and copy files from here. |
| `write` | Write, copy and sync files here. The agent's `edit` needs both `read` and `write`. |
| `run` | Run commands, open terminals and manage jobs. |
| `screen` | See the screen. |
| `control` | See and use the screen, mouse and keyboard, and share the clipboard when enabled. |
| `forward` | Forward ports in either direction. |

**`folders` only limits `read` and `write`.** A machine with `run` can use commands to reach any file the account can. The file tools keep reach's own keys and settings out. When writes are limited to certain folders, incoming copies and sync skip symbolic links and report them.

## When you are asked

```
reach mode
reach mode ask
```

The first shows the mode here. The second changes it. Each instance decides when to ask. The mode only applies to actions you've allowed.

| Mode | Use the screen | Move a copy or sync from cable to network | Run commands, make changes or open connections |
|---|---|---|---|
| `default` | Ask, then allow after 5 seconds | Ask, then allow after 10 seconds | Go ahead |
| `ask` | Ask, then refuse after 30 seconds | Ask, then allow after 10 seconds | Ask, then refuse after 30 seconds |
| `bypass` | Go ahead | Go ahead | Go ahead |

The times apply if you don't answer.

- **Screen.** After 10 minutes without use, reach asks again. A refusal lasts a minute.
- **Cable.** The machine that started the transfer asks. Choose **Use the network** or **Wait for the cable**. reach remembers the answer for a minute for other transfers to or from that machine.
- **Commands and changes.** In `ask` mode the machine doing the work asks before starting a command, terminal or job, writing or editing a file, receiving a copy, starting a sync, connecting to a port or opening a reverse port. Reading and searching need no answer.
- **Changes in File Explorer or Finder.** In `ask` mode reach asks before the first one and refuses after 20 seconds. A yes holds until 10 minutes pass without a change, a no for a minute.

In `ask` mode, **Allow all for 15 minutes** on a command or change also covers the screen and File Explorer or Finder for that machine. The cable question stays separate. On Windows the admin instance offers only Yes and No.

Only `ask` holds back a machine with `run`. In the other modes it could change the mode itself.

## What macOS asks

If a command or a drive waits the first time it uses the local network, Desktop, Documents or Downloads, look at the Mac's screen. macOS asks once for each. To allow the folders together and reach others such as Mail, add `/Library/PrivilegedHelperTools/reach` under Full Disk Access. The local network has its own setting, under Privacy & Security, Local Network.

## The admin instance

```
reach --system invite        # Windows, in an administrator's terminal
sudo reach --system invite   # macOS or Linux
```

Run the printed `reach join` command on the other machine. For a Mac named `mac`, you can then run `reach run mac-admin 'whoami'` from there.

`--system` selects the instance **here**. To use an admin instance **there**, give its name from `reach status`. Its usual name ends in `-admin`. It has its own key, pairings, settings and mode. Pairing with a user gives no admin access by itself.

From the same administrator's terminal, use `reach --system status` to see the admin pairings here or `reach --system mode ask` to change its mode. On macOS and Linux put `sudo` first.

## Settings

Each instance keeps `config.toml`, its private `key`, the last addresses in `addresses.json` and [the log](#the-log) together.

| System | Your instance | Admin instance |
|---|---|---|
| Windows | `%LOCALAPPDATA%\reach` | `%ProgramData%\reach` |
| macOS | `~/.config/reach` | `/Library/Application Support/reach` |
| Linux | `~/.config/reach` | `/etc/reach` |

If you set `REACH_DIR`, reach uses the `user` and `system` folders under it. Use the same setting for `serve` and the commands that talk to it.

Edit the existing values above the first section heading in `config.toml`. For example, on a machine called `mac` the user settings might look like this.

```toml
name = "mac"
port = 4747
listen = "0.0.0.0"
cable = true
mode = "default"
clipboard = false
files = false
```

- `name` is what this machine calls itself when pairing. `[peers]` holds the machines it knows, their IDs, groups, ports and addresses. Use the [pairing and access commands](#who-may-do-what) to change them.
- `port` is the TCP port, 4747 for a user and 4748 for admin. If you change it, pair again so the other machine knows the new port.
- `listen` defaults to all IPv4 addresses. Set one address to listen there only. reach waits for that address to be available.
- To turn off USB setup on Windows, set `cable = false` in `%ProgramData%\reach\config.toml`.
- `mode`, `clipboard` and `files` store what you set with the commands of those names. Add [your own groups](#make-your-own-group) as `[groups.name]` sections.

Changes to rights apply from the next request, and within 10 seconds to a drive that is open. For `port`, `listen` or `cable`, run `reach install` again or restart a foreground `reach serve`.

## The log

Look in `reach.log` in the [settings folder](#settings) of the machine doing the work. Each incoming request gets a line with the time, machine name and what it asked for, even if refused. Only the short checks whether this machine is there get none. In File Explorer or Finder, changes get a line each time their kind or folder changes. Files that are only read there aren't listed. This can include command lines, paths and search terms. The log leaves out the contents of copied files.

The log also shows pairing, startup and changes of connection. For USB problems check the Windows admin log for `cable:` lines. Once the log passes 5 MiB, reach moves it to `reach.old.log` on the next entry.

## Update or remove reach

To update, repeat [Install](README.md#install) with the new download, on both machines. `install` uses the copy you run. It restarts both instances. Windows keeps them running with scheduled tasks and adds a TCP firewall rule for reach on all networks. macOS uses a launch agent and a system daemon.

Run `reach uninstall` as yourself and approve the administrator request. It stops both instances and removes the installed program and its startup entries. Windows also removes the firewall rule and restores the usual USB driver. Wait for the Windows message that removal is complete.

**Keys and settings stay in both folders**, so a later install can use the same pairings. Only `reach files` goes back to off.

## Linux

```
chmod +x reach-linux-x86_64
./reach-linux-x86_64 serve
```

Run the [Linux build](https://github.com/Bug-Finderr/reach/releases) in a normal terminal. Keep it open. In another terminal in the same folder, use `./reach-linux-x86_64 status` and the other commands the same way. To update, stop the foreground process with Ctrl+C and start the new download. To remove it, stop it and delete the binary.

For a separate [admin instance](#the-admin-instance), keep `sudo ./reach-linux-x86_64 --system serve` running too.

Linux has no installer, uninstaller, clipboard sharing or screen glow. It can't show other machines in its file manager, but they can show its files. If the other machine may write in any of them, each shared folder can then get a hidden `.smb-streams` folder, for what a Mac or Windows keeps next to a file. It can't show questions, so the [mode table](#when-you-are-asked) applies as if nobody answered. In `ask` mode reach refuses screen use, commands, changes and connections. A copy can still move to the network.

## Common problems

| What happened | What to try |
|---|---|
| `reach is not running here` | Run `reach install` on Windows or macOS. To try it in the foreground, run `reach serve` in a normal terminal. On Windows, `--system serve` needs the protected folder that `install` creates. |
| `cannot use port` | Check for an instance already running. If another program needs that port, change [`port`](#settings). |
| The code has expired or was used | Make a fresh invite. Run the printed command on the other machine. |
| `no machine called` | Check `reach status` on the instance you're using. The admin list is separate. |
| Mac missing on USB | Unplug the cable and plug it back in. Check the [admin log](#the-log) for a request to restart Windows or another program using the port. |
| Can't connect after changing networks | Connect by cable once and run `reach status`. If that fails, pair again with the same `--as` and `--allow`. |
| `another machine answered, or another version of reach` | Check the address and `reach --version` on both machines. |
| `not allowed` | Check “you may there” in `reach status`. Check the [folders](#make-your-own-group) and [mode](#when-you-are-asked) on that machine. |
| Git Bash changes a path starting with `/` | Run `export MSYS_NO_PATHCONV=1` in Git Bash. |
| Windows couldn't restore the USB driver | Uninstall the Mac's USB port in Device Manager and plug the Mac back in. |
