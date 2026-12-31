---
name: asf
description: Finds and reads past coding-agent sessions. Use when asked to search sessions in a working directory, recover earlier user messages, or inspect a session by name, topic, ID, or transcript path.
---

# ASF

```sh
asf 'session name' -n 1                      # find a session by name
asf --cwd . --paths                          # list sessions recorded in this directory
asf --since 24h                              # list sessions active in the last day
asf --cwd . -c 'staging directory' --paths    # find sessions by transcript text
```

Start with name search: it matches a saved list, refreshed in the background; `--fresh` scans everything now. Add `-c` when the words are in the conversation. `--cwd` matches the exact recorded directory, not its subdirectories, and limits which transcripts `-c` scans. `-c` returns sessions, not individual messages, and includes assistant and tool text. Raise the default limit of 20 sessions with `-n`.

For Antigravity, `asf -a agy 'saved title'` searches the native title and opening prompt. Add `--sub` for child sessions. A default read shows chat only; `asf -r SESSION --tools` includes tool calls and results, and `--role tool` selects the results. A session with no visible chat can still have tool activity. <!-- Pi/OpenAI -->

For individual matches, use `grep`. The terminal shows a Markdown list labeled `Match` and `Context`. With `-B` or `-A`, it prints full messages instead of excerpts. Piped output remains one excerpt per line with its `path:record`. `--role` filters hits, not context. Use `--re` for a regex or repeat `--cwd` to search multiple directories.

```sh
asf grep --cwd . --role user -B1 -A1 'staging directory'
asf -r SESSION --around 42                   # use the path and record number from a hit
asf -r SESSION --role user --tail 20          # recover recent user-role messages
```

A user-role message can include automation or quoted text. Read the surrounding messages before attributing it to the user.

<!-- PI/OpenAI: public ASF skill. -->
