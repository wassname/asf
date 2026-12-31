# asf - agent session finder

Find a past coding-agent session by its name, or by anything said inside it. Claude Code,
Codex, Pi, OpenCode, Gemini, Copilot, Hermes, and Antigravity.

![asf picker: searching example sessions for timeout, with a preview of the selected session](docs/assets/picker.png)

Run `asf` in a terminal to pick a session. Type to search by name, `Ctrl-Q` to search inside
sessions, and `Enter` to print the command that reopens the selected session.
Press `?` for picker keys. Piped or run by an agent, bare `asf` prints common commands
instead. `asf --help` lists every option.

```sh
asf -n 20            # the newest sessions
asf --since 24h      # sessions active in the last day; also 7d or 2026-12-25
asf --cwd .          # sessions from this directory
```

Name search is quick because it reads a saved list of sessions, adds any made since, and
refreshes the list in the background. It also checks the 200 newest sessions for new activity;
a change to an older one can take one more search to appear. `asf --fresh` scans everything
now. The first run has to scan.

## For agents

The [ASF skill](skills/asf/SKILL.md) shows how to find and read past sessions.
To search transcript text with ripgrep and return sessions from this exact working directory:

```sh
asf --cwd . -c 'staging directory' --paths
```

For matching messages instead of sessions, use `asf grep`:

```sh
asf grep --cwd . --role user -B1 -A1 'staging directory'
```

<!-- PI/OpenAI: skill link and working-directory search examples. -->

## Install

Download a [prebuilt Linux binary](https://github.com/wassname/asf/releases/latest),
or install from a checkout with current stable Rust:

```sh
cargo install --path . --locked
```

On Ubuntu, install `sqlite3` only if you read Hermes or Antigravity sessions:

```sh
sudo apt install sqlite3
```

<!-- PI/OpenAI: demo and install instructions. -->
