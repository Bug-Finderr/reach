# Runs as root, with EXE (this program), WHO (the person's user ID) and REMOVE (1 or empty) set above.
set -eu
folder=/Library/PrivilegedHelperTools
target=$folder/reach
daemon=/Library/LaunchDaemons/dev.reach.system.plist
home=$(dscl . -read "/Users/$(id -un "$WHO")" NFSHomeDirectory | cut -d' ' -f2-)
agent=$home/Library/LaunchAgents/dev.reach.user.plist

stop() {
  launchctl bootout "$1" 2>/dev/null || true
  i=0
  while launchctl print "$1" >/dev/null 2>&1 && [ $i -lt 50 ]; do sleep 0.2; i=$((i + 1)); done
}
stop system/dev.reach.system
stop "gui/$WHO/dev.reach.user"

if [ -n "$REMOVE" ]; then
  rm -f "$daemon" "$target"
  if [ "$(readlink /usr/local/bin/reach)" = "$target" ]; then rm -f /usr/local/bin/reach; fi
  sudo -u "#$WHO" rm -f "$agent"
  echo "reach is removed. Its keys and settings are still in /Library/Application Support/reach and $home/.config/reach."
  exit 0
fi

# Never written in place: macOS stops programs whose file changes under them.
install -d -o root -g wheel -m 755 $folder
if [ "$EXE" != "$target" ]; then
  install -o root -g wheel -m 755 "$EXE" $target.new
  xattr -c $target.new
  mv -f $target.new $target
fi
mkdir -p /usr/local/bin
if [ ! -e /usr/local/bin/reach ] || [ "$(readlink /usr/local/bin/reach)" = "$target" ]; then
  ln -sf $target /usr/local/bin/reach
else
  echo "/usr/local/bin/reach is another program, so this one is $target."
fi

plist() {
  cat <<END
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>Label</key><string>$1</string>
  <key>ProgramArguments</key><array><string>$target</string>$2<string>serve</string></array>
  <key>KeepAlive</key><true/>
  <key>ProcessType</key><string>Interactive</string>
</dict></plist>
END
}
plist dev.reach.system '<string>--system</string>' > "$daemon"
chmod 644 "$daemon"
# Written as the person, since root should not write into a folder someone else controls.
sudo -u "#$WHO" mkdir -p "$home/Library/LaunchAgents"
plist dev.reach.user '' | sudo -u "#$WHO" tee "$agent" >/dev/null
launchctl enable system/dev.reach.system
launchctl bootstrap system "$daemon"
launchctl enable "gui/$WHO/dev.reach.user"
launchctl bootstrap "gui/$WHO" "$agent" || echo "The user part starts when they next log in."
