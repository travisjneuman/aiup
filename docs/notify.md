# Update notifications | aiup

`aiup notify` checks for updates and shows a desktop notification on macOS, Linux, or Windows when updates are ready. It installs nothing. aiup installs no background daemon or scheduled job: if you want periodic notifications, add a schedule yourself using one of the examples below.

## What it does

```bash
aiup notify            # check, notify if the list of ready updates changed
aiup notify --always   # check, notify whenever updates are ready
```

1. It runs the same read-only check as `aiup check` (without looking up release notes).
2. It prints one summary line, such as:
   `aiup: 3 updates ready. codex, gemini, wrangler. Run aiup to install updates.`
   or `Everything is up to date.` (or `No verified updates are ready.` if checks had warnings).
3. When updates are ready, it shows a desktop notification:
   - **macOS:** via `osascript` (uses Script Editor notification permissions)
   - **Linux:** via `notify-send`, falling back to `gdbus` (`org.freedesktop.Notifications`)
   - **Windows:** via a Windows PowerShell toast notification
4. It remembers the last notified update set in `notify-last.txt` (`~/.local/share/aiup/notify-last.txt` on macOS, `${XDG_STATE_HOME:-~/.local/state}/aiup/notify-last.txt` on Linux, `%LOCALAPPDATA%\aiup\state\notify-last.txt` on Windows). The next run notifies again only when the list changes. `--always` notifies every time updates are ready.

Exit status is 0 after a check (with or without updates), 1 when the check could not run, 2 for invalid arguments, and 130 after Ctrl-C.

## macOS: run every morning with launchd

A `launchd` user agent runs inside your login session, so notifications show up reliably and run after wake if the Mac was asleep at 9:00. Save this as `~/Library/LaunchAgents/com.example.aiup-notify.plist`, replacing `YOUR-NAME` with your macOS username:

```xml
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>com.example.aiup-notify</string>
  <key>ProgramArguments</key>
  <array>
    <string>/Users/YOUR-NAME/.local/bin/aiup</string>
    <string>notify</string>
  </array>
  <key>StartCalendarInterval</key>
  <dict>
    <key>Hour</key>
    <integer>9</integer>
    <key>Minute</key>
    <integer>0</integer>
  </dict>
  <key>StandardOutPath</key>
  <string>/Users/YOUR-NAME/Library/Logs/aiup-notify.log</string>
  <key>StandardErrorPath</key>
  <string>/Users/YOUR-NAME/Library/Logs/aiup-notify.log</string>
</dict>
</plist>
```

Load it once:

```bash
launchctl bootstrap "gui/$(id -u)" ~/Library/LaunchAgents/com.example.aiup-notify.plist
```

To stop and remove it:

```bash
launchctl bootout "gui/$(id -u)/com.example.aiup-notify"
rm -f ~/Library/LaunchAgents/com.example.aiup-notify.plist
```

If nothing appears the first time, open **System Settings > Notifications > Script Editor** and allow notifications.

## macOS or Linux: run with cron

Run `crontab -e` and add a line (for example, daily at 9:00):

```cron
0 9 * * * $HOME/.local/bin/aiup notify >> $HOME/.local/share/aiup-notify.log 2>&1
```

On macOS, `cron` does not run while the Mac sleeps and desktop notifications from `cron` may not display; `launchd` is more reliable there.

## Linux: run with a systemd user timer

Create `~/.config/systemd/user/aiup-notify.service`:

```ini
[Unit]
Description=Check for aiup updates

[Service]
Type=oneshot
ExecStart=%h/.local/bin/aiup notify
```

Create `~/.config/systemd/user/aiup-notify.timer`:

```ini
[Unit]
Description=Daily aiup update check

[Timer]
OnCalendar=daily
Persistent=true

[Install]
WantedBy=timers.target
```

Enable it:

```bash
systemctl --user enable --now aiup-notify.timer
```

## Windows: run with Task Scheduler

Create a basic task in Task Scheduler that runs `%LOCALAPPDATA%\Programs\aiup\bin\aiup.exe` with the argument `notify` on your preferred schedule, configured to run only when you are logged on so toast notifications can appear.

## Using the output in your own scripts

For structured output, use `aiup check --json` (schema `aiup-check-v1`):

```bash
aiup check --json | python3 -c 'import json,sys; print([t["tool"] for t in json.load(sys.stdin)["tools"] if t["result"] == "available"])'
```
