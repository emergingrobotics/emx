---
name: using-emx
description: Drive the emx terminal editor from a shell or a coding agent - open a file at a line in the user's emx, move the cursor, list open buffers, reload or save them, stream editor events, see how a file changed on disk against its buffer, and apply a unified diff to an open buffer without saving. Use when the user runs emx (an Emacs-keybinding terminal editor), asks to show them a file or location "in my editor", wants an agent's edit to land in an emx buffer, sets EDITOR to emx, or mentions emx open, emx goto, emx list-buffers, emx reload, emx save-all, emx events, emx diff-external, emx apply-patch, emx --wait or emx --no-server.
---

# Using emx

emx is a terminal editor with Emacs keybindings, built for a human and coding
agents working on the same files. The first `emx` a user starts runs a
**session server** in the background; every later `emx` in any terminal
attaches to it, so all terminals share the same buffers. The server watches
every open file: when you (an agent), a build tool or `git` rewrites a file on
disk, the user's buffer follows it without losing their unsaved edits.

The subcommands below talk to that running server over its Unix socket. They
**never start a server**: with no emx running they fail with `no server
running`. They act on the session of the user running them (the socket is per
effective UID), so `sudo emx ...` does not reach the user's session.

## Commands for scripts and agents

| Command | Does |
| --- | --- |
| `emx open FILE[:LINE[:COL]]` | Show FILE in the most recently active emx terminal, at the position if given |
| `emx open --wait FILE` | Same, then block until the user is done with the buffer (`C-x #` or killing it) |
| `emx goto LINE[:COL]` | Move point in the buffer the most recently active terminal shows |
| `emx goto FILE:LINE[:COL]` | Move point to a position in FILE (opening it if needed) |
| `emx list-buffers` | Table of buffers, most recently shown first: `*` modified flag, name, size, path |
| `emx list-buffers --json` | The same as one JSON array |
| `emx reload [FILE]` | Read FILE's buffer again from disk, or every unmodified file buffer |
| `emx save-all` | Save every modified file buffer without asking; saves that would ask are reported instead |
| `emx events` | Print buffer, file and cursor events as JSON lines until interrupted |
| `emx diff-external FILE` | Unified diff of how FILE changed on disk against its buffer |
| `emx apply-patch FILE` | Apply a unified diff read from stdin to FILE's open buffer; never saves |
| `emx help COMMAND` | Full help for one command |

Lines and columns are 1-based. `FILE:LINE[:COL]` is taken as a position only
when no file has that whole name, so a file literally called `notes:12` opens
as itself. Relative paths are resolved against the command's working
directory.

Every command exits `0` on success and `1` on any failure, with the reason on
stderr prefixed `emx:`. Common reasons:

| Message | Meaning |
| --- | --- |
| `no server running` | No emx session for this user; ask the user to start `emx` |
| `no emx client is attached; run 'emx FILE' in a terminal first` | `open` and `goto` show a buffer in a terminal, and none is attached |
| `no buffer visits FILE` | The file is not open in the session (`apply-patch` and `diff-external` work only on open buffers) |
| anything from `apply-patch` | Malformed patch, a hunk did not apply, or the buffer is read-only or over 16 MiB; nothing changed |

## Typical tasks

**Show the user a location.** After finding something they should look at:

```sh
emx open src/server/mod.rs:218
```

**Put your edit into the user's buffer instead of over their file.** When the
user has the file open with unsaved changes, writing the file on disk still
works (emx merges it, see below), but applying the change to the buffer is
cleaner: it lands on top of their unsaved edits as **one** change that `C-/`
undoes, and the file on disk is untouched until they save.

```sh
diff -u old.rs new.rs | emx apply-patch src/lib.rs
git diff src/lib.rs | emx apply-patch src/lib.rs
```

If any hunk does not apply, the buffer is left exactly as it was and the
command exits `1`. It never saves; run `emx save-all` afterwards only if the
user asked for the file to be written.

**Check what is open and unsaved before touching files:**

```sh
emx list-buffers --json
```

```json
[{"name":"lib.rs","path":"/w/src/lib.rs","modified":true,"size":1234},
 {"name":"*scratch*","path":null,"modified":false,"size":0}]
```

`modified: true` means the user has unsaved edits in that buffer. A path that
is not valid UTF-8 appears as `{"bytes_b64": "..."}` instead of a string.

**See what an outside write did to a buffer:**

```sh
emx diff-external src/lib.rs
```

**Watch the session.** `emx events` prints one JSON object per line:

```json
{"type":"event","event":{"BufferSaved":{"path":"/w/src/lib.rs","name":"lib.rs"}},"v":3}
{"type":"event","event":{"ExternalChange":{"path":"/w/src/lib.rs","kind":"Reloaded"}},"v":3}
{"type":"event","event":{"ExternalChange":{"path":"/w/src/lib.rs","kind":{"Merged":{"conflicts":1}}}},"v":3}
```

`"v"` is the protocol version (currently `3`); check it if you parse the
stream. The `event` object has one key, the event kind:

| Kind | Fields |
| --- | --- |
| `BufferOpened`, `BufferKilled`, `BufferSaved` | `path` (null for a buffer with no file), `name` |
| `ExternalChange` | `path`, `kind`: `"Reloaded"`, `"Appended"`, `"Conflict"`, `"Deleted"`, `"Truncated"`, `{"Renamed":{"to":PATH}}` or `{"Merged":{"conflicts":N}}` |
| `CursorMoved` | `client`, `path`, `line`, `col`, `offset` |
| `ClientAttached`, `ClientDetached` | `client` |

Read it with a pipeline that stops when you are done, for example
`emx events | head -n 5`; the command ends cleanly when its reader goes away.

**Use emx as `$EDITOR`** (git commit messages, `crontab -e`):

```sh
export EDITOR="emx --wait"
```

`emx --wait FILE...` returns only when every FILE's buffer is done with.

## How emx treats files changed on disk

You never have to tell emx that you changed a file.

- A buffer with **no unsaved edits** is reloaded from disk.
- A buffer **with unsaved edits** gets the disk change merged into them. Edits
  to different parts combine; where both sides changed the same lines the
  buffer shows both, git style:

  ```
  <<<<<<< buffer
  the user's lines
  =======
  the file's lines
  >>>>>>> disk
  ```

  The file on disk is never written for the user. The modeline shows `[ext]`
  or `[ext: N conflicts]` until they save.
- Files larger than 16 MiB, or any file when the user set
  `merge_external = false`, are only flagged `[CONFLICT]`, not merged.

So when the user has unsaved edits in a file you need to change, prefer
`emx apply-patch` (no conflict markers, one undo step) over rewriting the file,
and tell the user what you changed either way.

## Running emx itself

| Command | Does |
| --- | --- |
| `emx FILE...` | Open files in a terminal, attaching to (or starting) the session server |
| `emx --no-server FILE` | A standalone editor in this process, with no session server |
| `emx server --detach` | Start the session server in the background and return once it accepts connections |
| `emx --version` | Print the version |

Do not start an interactive `emx` from an agent's shell: it takes over the
terminal. Use the subcommands above against the user's session instead.

The session server exits by itself 3 seconds after its last terminal closes,
but stays up while any buffer has unsaved changes. Its config,
`~/.config/emx/config.toml`, is read only when the server starts.

## Installing this skill

emx carries this skill inside its binary:

```sh
emx print-skill              # print this SKILL.md to stdout; installs nothing
emx install-skill            # install it into the agent-neutral skills store
emx install-skill --force    # replace a different copy already installed
```

`install-skill` writes `using-emx` into the skills store:
`$SM_DEFAULT_STORE_DIR` if set, else `~/skills` (`--dir DIR` installs into
`DIR` instead, for one run). Then `sm sync` (skills-mapper) mirrors it into each
agent's own skills folder, such as `~/.claude/skills`. An identical copy
already installed is left alone; a different one is refused with exit status
`3` unless `--force` is given. Other failures exit `1`.
