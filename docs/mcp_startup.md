# Run one Oko server for every session

[← Back to Oko](../README.md)

`oko mcp --port PORT` runs Oko as one local HTTP server that every Claude Code
session connects to, instead of one process per session:

- **One process, one index per repository.** A repository is scanned and
  watched once, however many sessions search it. Each session searches the
  directory it started in (Claude Code sends it in the `X-Oko-Directory` header).
- **Two tools:** `search` for code, and `history` for past sessions of the
  Claude Code profile the session runs in.
- **Status:** `oko status --port PORT` shows the server's memory, what it holds,
  the largest indexes on disk and what Jev has cost.

Details: [shared server](mcp.md#shared-server---port),
[session history](mcp.md#session-history). The steps below are for macOS.

## 1. Install Oko

`--port` is not in a published release yet, so build it from this repository's
`feat/serve` branch. You need [Rust](https://rustup.rs/) and ripgrep:

```zsh
brew install ripgrep
git clone --branch feat/serve https://github.com/caseycs/oko.git && cd oko
cargo install --path . --bin oko --locked
which oko             # must be ~/.cargo/bin/oko; a Homebrew or install-script oko earlier on PATH has no --port
oko auth login        # saves your TypeSafe key in the macOS Keychain
```

To update later, `git pull` on `feat/serve` and rerun `cargo install` and the setup below. Do
not run `oko upgrade`: it installs the latest published release, which has no
`--port`.

## 2. Connect Claude Code

```zsh
oko setup --client claude --port 9437 --root ~
```

This copies `oko` and ripgrep to `~/Library/Application Support/Oko/bin`, the
copy the server runs. It also adds a user-scoped connection to
`http://127.0.0.1:9437/mcp` that names this profile (`X-Claude-Config-Dir`), so
`history` searches this profile's sessions, plus the hooks, the permission for
`search` and the search guidance in your Claude Code user settings. For each
other Claude Code profile, run it again with that profile's
`CLAUDE_CONFIG_DIR=...` in front.

Or connect by hand, without hooks or guidance (the server still needs the copy
from setup, or point step 3 at `$(command -v oko)`):

```zsh
PROFILE="${CLAUDE_CONFIG_DIR:-$HOME/.claude}"
claude mcp add-json --scope user oko \
  '{"type":"http","url":"http://127.0.0.1:9437/mcp","headers":{"X-Oko-Directory":"${PWD}","X-Claude-Config-Dir":"'"$PROFILE"'"},"alwaysLoad":true}'
```

The quoting is deliberate: `${PWD}` reaches Claude Code as written, and it fills
in each session's directory itself; `$PROFILE` is filled in now, with the
profile this connection belongs to.

## 3. Start it at login

This writes a LaunchAgent that starts the server at login and restarts it if it
stops, then starts it now. It runs from your home folder, so the key comes from
the Keychain, never from a repository's `.env`; on the first start macOS may ask
to let Oko read it: choose **Always Allow**.

```zsh
OKO="$HOME/Library/Application Support/Oko/bin/oko"
PORT=9437
mkdir -p ~/Library/LaunchAgents ~/Library/Logs
cat > ~/Library/LaunchAgents/oko.mcp.plist <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>oko.mcp</string>
  <key>ProgramArguments</key>
  <array><string>$OKO</string><string>mcp</string><string>--port</string><string>$PORT</string></array>
  <key>WorkingDirectory</key><string>$HOME</string>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>StandardErrorPath</key><string>$HOME/Library/Logs/oko.log</string>
</dict>
</plist>
EOF
launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/oko.mcp.plist
```

## 4. Keep worktrees out of a parent folder's index

A session started in a folder that holds several repositories (not a Git
repository itself) searches everything below it. Git worktrees there are full
copies of their repository: they make that index larger and can put the wrong
copy first. Oko lists files with ripgrep, which reads `.ignore` files at any
level, so skip them in the parent folder:

```zsh
cat >> ~/work/.ignore <<'EOF'
# Git worktrees: copies of repositories indexed on their own.
/*.worktrees/
/worktrees/
EOF
```

Replace `~/work` with your folder and the patterns with where your worktrees
live. A leading `/` limits a pattern to the folder the `.ignore` is in. Either
way, a worktree or repository searched directly is still indexed whole:
`.ignore` only shapes the parent's index. Hidden folders, such as
`.claude/worktrees/`, are skipped already. The next search uses the change; no
restart is needed. Inside a Git repository, `.gitignore` works the same way;
outside one, ripgrep ignores `.gitignore`, so use `.ignore`.

## 5. Check and manage it

```zsh
oko status --port 9437                          # running, memory, indexes, Jev cost
claude mcp list                                 # oko connected
launchctl kickstart -k gui/$(id -u)/oko.mcp     # restart, e.g. after an update
launchctl bootout gui/$(id -u)/oko.mcp          # stop until the next bootstrap
tail -f ~/Library/Logs/oko.log                  # server log
```

Start a new Claude Code session and check `/mcp`. To skip the permission prompt
for session history, add `mcp__oko__history` to `permissions.allow` in your
Claude Code settings.
