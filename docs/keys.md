# Keys

The input line of the terminal interface: what each key does, how a draft
of several lines is written, what happens to a paste, what Tab completes,
and where the history of what you entered is kept.

All of it is the same in a terminal that runs the session (`--foreground`)
and in one attached to a session that runs elsewhere — the default, see
[A session in the background](sessions.md#a-session-in-the-background).
The line REPL atelier falls back to when its input or output is not a
terminal reads whole lines and has none of this.

## Entering a line, and writing several

| Key | |
|-----|---|
| Enter | Enter the draft. While a turn runs it is [queued](quickstart.md#the-repl-vs-the-inline-tui) for it |
| Ctrl-J, Alt-Enter | Start a new line in the draft |
| `\` then Enter | The same: a backslash just before the cursor is replaced by the new line |
| Shift-Enter | A new line, on a terminal that tells it from Enter (see [Terminals](#terminals)) |

A draft of several lines is shown a line a row, the prompt `›` on its first
row only, and is entered whole: the model gets it with its newlines. A line
longer than the window wraps onto the next row.

The status strip is the last row, under the draft; what the input line
shows for a moment — the candidates of a completion, the search through
the history, a word about a key — is between the two.

The draft takes as many rows as it needs, up to half of the rows the window
has besides the status strip, and at most 12. A longer one shows the rows
around the cursor, with `↑` or `↓` in front of the first or last row shown
when there is more that way.

## Moving and editing

| Key | |
|-----|---|
| Left, Right, Ctrl-B, Ctrl-F | One character |
| Ctrl-Left, Ctrl-Right, Alt-B, Alt-F | One word |
| Home, End, Ctrl-A, Ctrl-E | The start and the end of the line the cursor is on |
| Up, Down, Ctrl-P, Ctrl-N | One row, in a draft of several; from its first or last row, the [history](#history) |
| Backspace | Delete the character before the cursor |
| Delete, Ctrl-D | Delete the character under it (Ctrl-D on an empty line [leaves](#other-keys)) |
| Alt-Backspace | Cut the word before the cursor |
| Alt-D, Ctrl-Delete | Cut the word after it |
| Ctrl-W | Cut back to the last space: the word before the cursor with its punctuation, a path for instance |
| Ctrl-U | Cut from the start of the line to the cursor |
| Ctrl-K | Cut from the cursor to the end of the line; at the end of a line, the line break |
| Ctrl-Y | Put back what was last cut |
| Ctrl-C | Clear the draft. Ctrl-Y puts it back |

A word is a run of letters, digits and `_`. Cuts made one after the other are
put back together by one Ctrl-Y. At the start of a line Ctrl-U cuts the
line break before it, which joins the line to the one above.

Characters that take two columns (CJK, most emoji) count as two when the
draft is wrapped and when the cursor is placed. A tab is shown as four
spaces and stays a tab in what is entered.

## History

What you enter at the prompt is kept, and Up brings it back.

| Key | |
|-----|---|
| Up, Ctrl-P | The line entered before. In a draft of several lines, first the row above |
| Down, Ctrl-N | The line entered after; past the newest, the draft you were writing |
| Ctrl-R | Search back through what was entered |

The draft you were writing when you pressed Up is kept and comes back with
Down. A line brought back can be edited and entered like any other; once
edited it is the draft, and Up and Down from there keep it. A line of
several lines comes back whole, the cursor at its end: Up goes through its
rows before it goes further back.

**Ctrl-R** opens a search under the input line. Type any part of a line:
the newest line that contains it is shown on the input line.

| Key, in a search | |
|-----|---|
| a character | One more to look for |
| Backspace | One less; with none left, the search is given up |
| Ctrl-R, Up | The next line further back that contains it |
| Ctrl-S, Down | The next one back towards the newest |
| Enter, Tab | Take the line shown: it is the draft, to edit or to enter. It is not entered |
| Esc, Ctrl-G, Ctrl-C | Give up: the draft is as it was |

Any other key takes the line and then does what it does.

### Where it is kept

The history is the project's. It is in the
[project's state directory](sessions.md#where-atelier-keeps-a-projects-state),
which is yours and outside the project:

```
$XDG_STATE_HOME/atelier/projects/<project>/input-history.jsonl
```

(else under `~/.local/state`; `ATELIER_STATE_DIR` moves it with the rest).
Every terminal of the project reads and appends the same file, whether it
runs the session or is attached to one, so a line entered in one is there
in the others the next time you press Up; two terminals that enter lines at
the same moment lose neither. The file is readable by you alone.

It holds the last 1000 entries and at most 2 MiB; the oldest go first. Each
entry is one line of JSON — `{"at": <seconds>, "text": "…"}`, plus where
the [folded pastes](#pasting) in it are — so the file can be read and
edited by hand.

**To clear the history, remove the file.** A terminal that is open forgets
it the next time you press Up.

### What is not kept

- A line that **starts with a space**: the way to enter something that
  leaves no trace.
- The same line twice in a row.
- A line of more than 1 MiB (a very large paste): the terminal that entered
  it has it until it closes, and it is not written to the file.
- Anything typed elsewhere than at the prompt: the answer to a
  [question](#questions-and-approvals), the key that answers an approval,
  what you type to a running command after
  [Ctrl-T](tools.md#a-command-you-can-type-to), and the prompt line of
  [Atelier Manager](#the-managers-prompt-line) — whose orders have a
  history of their own, apart from every project's.

The [Manager agent](manager.md)'s conversation has a history of its own,
kept with its own state, like any session's.

## Pasting

atelier asks the terminal to mark what is pasted (bracketed paste), so a
paste is text and nothing else:

- **It never enters the line.** Its newlines start new lines in the draft,
  and Enter is still yours to press.
- Escape sequences and control characters in it are left out; tabs and
  newlines are kept.
- A paste of **more than 10 lines or 1000 characters** is shown folded, as
  one mark on the input line — `[pasted 312 lines: Traceback (most recent…]`
  — so that the draft stays readable and typing stays quick however much
  was pasted. The mark is one piece of the draft: the cursor steps over it,
  Backspace deletes it whole, and you can type before and after it. What is
  entered, and what the model gets, is the text itself, all of it.

When a draft of more than 20 lines is entered, the scrollback shows its
first lines and its last three, with a count of the lines left out between
them. From the history it comes back folded as it was.

While a full-screen screen is up (`/config`, `/workers`), a paste presses
none of its keys; in a field being edited there, it is typed into the
field. While a running command has your keyboard (Ctrl-T), the marking is
off: the command gets a paste as the terminal sends it, as it would in a
shell.

### A terminal that does not mark pastes

Some terminals send a paste as if it were typed, each of its newlines as
the Enter key: GNU screen before version 5 with its own paste, the Linux
console, and old ones. atelier asks the terminal whether it marks pastes,
and until the terminal has said so, or has marked one, it tells a paste by
how it arrives: **text with a line end in it and more text behind that line
end, all in one read of the terminal, is a paste**. Nobody types a line,
Enter and the start of the next within the same instant; a paste arrives
that way. It goes into the draft whole, as a marked one does, and nothing
of it is entered.

What that cannot do:

- A paste of **one line that ends in a newline** — a line copied whole,
  with nothing after it — is that line and Enter, as if typed: it is
  entered.
- A paste the terminal delivers in pieces is told only if its first piece
  has text behind a line end. The rest of it is waited for 50 ms at a
  time; a piece that comes later than that is typed keys, its newlines
  Enter.
- What a program types into such a terminal in one go (`screen -X stuff`,
  for one), several lines at once, is taken for a paste and waits in the
  draft for an Enter. So do lines you typed ahead while the machine was too
  busy for atelier to read any of them.
- A terminal that answers nothing atelier asks it is taken to be a
  program's doing — a script, `expect` — and gets none of this: every
  newline it sends is Enter.

## Completion

**Tab** completes what is before the cursor:

- **The name of a command**, when the draft starts with `/`: the built-in
  commands, your [command files](commands.md) and the prompts of connected
  [MCP servers](mcp.md), as `/help` lists them. A terminal attached to a
  session gets the names from the session, so they are those of the
  project it runs in; the first Tab there asks for them, and completes when
  they arrive. While a turn runs it completes from the names it already
  has, and says so if it has none yet.
- **A path.** After a command — `/image shots/lo` — it is completed from
  the directory the terminal is in, and a name with a space in it is put in
  double quotes. In a prompt, the word before the cursor is completed if it
  is the start of the path of a file that exists, from the session's
  directory, where the agent will look for it; any other word is left as it
  is, so Tab in the middle of a sentence does nothing. `~/` is your home
  directory, and a leading `@` stays in front of the path. A directory
  completes with its `/`, ready for the next name; a file or a command name
  with a space after it. Hidden files are offered only to a word that
  starts their name with a dot.

With one candidate, Tab completes it. With several, it completes as far as
they agree and lists them under the input line — commands with what they
do, files in columns, at most 8 rows.

| Key, with the list up | |
|-----|---|
| Tab | Go to the next candidate, which is put on the input line; around from the last to the first |
| Shift-Tab | The one before |
| Enter | Take the candidate Tab went to. It is not entered: the line is yours to finish. (With no candidate gone to, Enter enters the line as usual) |
| Esc | Give the list up: the word is as you typed it |

Any other key keeps what is on the line and does what it does; typing more
and pressing Tab again narrows the list. The list is drawn under the input
line and taken away again: nothing of it stays in the scrollback.

## Other keys

| Key | |
|-----|---|
| Ctrl-C | With a draft: clear it. On an empty line, while a turn runs: drop the queued messages, else stop the turn. Between turns: end the [`/loop`s](loops.md) |
| Ctrl-D | On an empty line: leave. The session [keeps running](sessions.md#a-session-in-the-background) unless it runs in this terminal |
| Ctrl-L | A clean screen: what was on it scrolls into the terminal's scrollback, and the input line, with its draft, is drawn at the top |
| Ctrl-T, Ctrl-] | Hand the keyboard to the running command, and take it back: see [A command you can type to](tools.md#a-command-you-can-type-to) |
| Ctrl-Z | Nothing but a word under the input line: atelier does not suspend (see [Terminals](#terminals)) |

## Questions and approvals

When the model [asks a question](tools.md#ask), the input line is the answer's:
it is edited with the keys of [Moving and editing](#moving-and-editing),
may be several lines, and takes a paste. Up and Down do not bring back
what you entered before, Tab completes nothing and Ctrl-R searches nothing
there — and the answer is not added to the history.

A tool approval is answered by one key — **y** once, **a** always, **n**,
Esc or Ctrl-C to deny — and by nothing else: what is pasted while it waits
is dropped, whatever letters it holds.

## The Manager's prompt line

The line [Atelier Manager](manager.md) opens for a message (**m**), an
order (**o**) or a directory (**n**, **h**) is edited with the keys of
[Moving and editing](#moving-and-editing), without Up and Down. It is one
line: a paste goes into it whole, its line breaks shown as `⏎` and sent as
line breaks, and never sends it. It has no completion, and no history but
the order line's: there, Up and Down (or Ctrl-P and Ctrl-N) go through
[the orders given from a dashboard](manager.md#the-order-lines-history).
Outside that line the dashboard acts on single keys, and a paste presses
none of them.

## Terminals

When it starts, atelier asks the terminal what it is and what it can do —
the questions terminals have answered since the VT100, which one that does
not know them ignores — and goes by the answers, never by `TERM` or other
variables of the environment. A terminal that answers nothing gets nothing
beyond bracketed paste.

- **Alt** combinations need a terminal that sends Alt as Escape, which most
  do. In macOS Terminal, turn on *Use Option as Meta key*; in iTerm2, set
  the Option key to *Esc+*. Ctrl-Left and Ctrl-Right do the same as Alt-B
  and Alt-F.
- **Shift-Enter** is a new line where the terminal can tell it from Enter,
  and atelier asks it to where it says it can: by the kitty keyboard
  protocol (its first level, which tells apart the keys that send the same
  bytes), or by xterm's `modifyOtherKeys` (level 1, and only if it is off:
  a level you set yourself is left as it is). Ctrl-Enter is a new line
  there too, and every other key does what it does elsewhere. The terminal
  is given back as it was found when atelier leaves, however it leaves,
  and for as long as a running command has your keyboard (Ctrl-T). On the
  full-screen screens (`/config`, `/workers`, the Manager's dashboard) a
  terminal that speaks kitty's protocol is not asked, and Shift-Enter is
  Enter there. On a terminal that has neither (GNU screen is one, and the
  Linux console is not asked) Shift-Enter arrives as a plain Enter: use
  Ctrl-J, Alt-Enter or a backslash before Enter.
- **When the window changes width**, some terminals wrap again the lines
  already on the screen and others cut them off, and atelier does not need
  to know which beforehand: it draws its input area so that the one place
  that differs between the two is the column the cursor ends up in, asks
  the terminal where its cursor is, and draws the area again from where it
  now starts. Where the column cannot tell (the draft has one row, or both
  kinds would put the cursor in the same place) it does not matter; where
  the terminal does not answer, atelier goes by what that terminal showed
  at an earlier resize, and failing that takes the smaller of the two
  distances. So the worst a resize does is leave rows of the old drawing
  above the new one, which Ctrl-L clears with everything else: it never
  takes a line of the scrollback.
- **In a very small window** the input area has no more rows than the
  window, and nothing in it is wider: a window of two rows has the draft
  and the status strip, without the line of output in progress, and a
  window of one row has the draft alone. A draft taller than the window
  shows the rows around the cursor. When a window is made smaller than
  what was drawn in it, the terminal moves the rows that no longer fit
  into its scrollback before atelier can take them back: they stay there,
  copies of the input area as it was, above the one that is drawn when the
  window grows again. Nothing of the conversation is lost or repeated.
- **Ctrl-Z does not suspend atelier.** The interface reads the keyboard key
  by key, so Ctrl-Z is a key and not the terminal's signal: it shows a word
  saying so. To get your shell back, leave with Ctrl-D — a session that
  runs in the background [goes on](sessions.md#a-session-in-the-background)
  and `atelier` attaches to it again — or use another window. A stop signal
  sent from elsewhere (`kill -STOP`, `kill -TSTP`) does stop the process,
  with the terminal left as atelier had set it; a terminal attached to a
  background session that stays stopped is dropped by the session, which
  goes on without it.

### What it was tried on

| Terminal | How | What was tried |
|----------|-----|----------------|
| GNU screen 4.09 | Automated, in atelier's tests (skipped where `screen` is not installed) | History, drafts of several lines, screen's own paste (unmarked), completion, Ctrl-L, Ctrl-Z, leaving; a window that changes width under a draft of several rows and under a list of candidates, and shrinks to one row, at both front ends |
| The tests' own terminal emulator, as a terminal that wraps and as one that cuts | Automated | All of the above, and: the kitty keyboard protocol, `modifyOtherKeys`, a terminal that marks no paste, one that answers nothing, the Linux console's answers, windows of one row and of one column |
| VTE 0.82 (the engine of GNOME Terminal, xfce4-terminal and others) | By hand, with the sequences atelier writes; atelier itself was not run in it | What it answers to atelier's questions, how it wraps on a resize, that it marks pastes |

Nothing else was tried. In particular the kitty keyboard protocol and
`modifyOtherKeys` have been run only against the tests' emulator, written
from their specifications: kitty, foot, WezTerm, ghostty, alacritty, iTerm2
and xterm themselves have not been, nor have tmux, Konsole, macOS Terminal,
Windows Terminal, the terminal of VS Code, or a real Linux console. No
terminal that cuts lines on a resize was at hand either: that behaviour is
the emulator's alone.
