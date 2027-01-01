---
name: asf
description: "Finds and reads past coding-agent sessions: Claude Code, Codex, Pi, OpenCode, Gemini, Antigravity, Copilot, Hermes. Use to search sessions by name, topic, date or directory, recover earlier user messages, read a session by ID or path, or continue another agent's work. Triggers: 'what did I ask before compaction?', 'show my earlier messages', 'find the agent working on X', 'resume the one about X', 'pick up where we left off'."
---

# ASF

```sh
asf 'session name' -n 1                      # find a session by name
asf --cwd . --paths                          # list sessions recorded in this directory
asf --since 24h                              # list sessions active in the last day
asf --cwd . -c 'staging directory' --paths    # find sessions by transcript text
```

Start with name search: it matches a saved list, refreshed in the background; `--fresh` scans everything now. Add `-c` when the words are in the conversation. `--cwd` matches the exact recorded directory, not its subdirectories, and limits which transcripts `-c` scans. `-c` returns sessions, not individual messages, and includes assistant and tool text. Raise the default limit of 20 sessions with `-n`.

For Antigravity, `asf -a agy 'saved title'` searches the native title and opening prompt. Add `--sub` for child sessions. A default read shows chat only; `asf -r SESSION --tools` includes one-line tool calls (with paths and commands placed first) and results, and `--role tool` selects the results. A session with no visible chat can still have tool activity. <!-- Pi/OpenAI -->

For individual matches, use `grep`. The terminal shows a Markdown list labeled `Match` and `Context`. With `-B` or `-A`, it prints full messages instead of excerpts. Piped output remains one excerpt per line with its `path:record`. `--role` filters hits, not context. Use `--re` for a regex or repeat `--cwd` to search multiple directories.

```sh
asf grep --cwd . --role user -B1 -A1 'staging directory'
asf -r SESSION --around 42                   # use the path and record number from a hit
asf -r SESSION --after 42                    # only messages numbered after #42 (cursor for follow-ups)
asf -r SESSION --role user --tail 20          # recover recent user-role messages
```

The last command also returns messages from before a compaction. In Pi, your own session is `"$PI_INTERCOM_SESSION_ID"`. A user-role message can include automation or quoted text. Read the surrounding messages before attributing it to the user.

## Continue another session's work

"Resume the one about X" usually means: carry on that work here, even if another agent started it.

1. Find it by name, then with `-c`. If several match, show the user the list and ask.
2. Read the end: `asf -r SESSION --tail 40`. For a long session, have a subagent return a brief: goal, state, decisions already made, files and commands, next steps, and the last few messages verbatim.
3. Check the brief before trusting it. Files may have moved, or never existed.

To reopen the original instead, `asf -u SESSION` prints the command for the user to run.

<!-- PI/OpenAI: public ASF skill. PI/Claude: triggers and continuing a session. -->
