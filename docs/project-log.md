# Project log

You ask for an entry. Claude writes a draft. Notion shows the log. Jade has no log panel.

Jade records nothing by itself. A failed build, a syntax error, or a crash does not go to the log. An entry
goes to Notion only after you press ⌘L and Enter.

## An entry

1. Press ⌘L from the editor or the terminal. The toolbar has a button for the same function.
   macOS Dictation starts at the same time, if Dictation is on in System Settings.
2. Jade collects the context, and Claude writes a draft from it. The field shows the draft in some seconds.
3. Do one of these:
   - Press Enter to send the draft as it is.
   - Speak (macOS Dictation) or type, then press Enter. Claude writes the entry again from your words, the
     draft, and the context. Your words have priority.
   - Press Esc to cancel.

An entry reads like a commit message: a title of one line and a short body.

The keys in the field:

- Enter sends. ⇧Enter adds a line. Esc cancels.
- Tab changes the kind: `Milestone`, `Note`, `Problem`, `Solution`. Claude selects the kind if you do not.
- If you press Enter before the draft is there, the draft goes when it comes.

### The context

| Source | Content |
|---|---|
| Code | The diff from the checkpoint of the last entry. For the first entry: the changes that are not committed |
| Output | The last 40 lines of the output panel: the last build or run |
| Claude Code | The questions and the answers of the sessions of this workspace, from the last entry |
| Editor | The file and the line of the caret, and the selected code |

### When there is no draft

- The context has nothing useful: the field says so. Your words are the note. Claude only makes them clean:
  it removes filler words and corrects clear recognition errors.
- Claude does not answer in 90 seconds: your words go to the log as they are, with the draft if there was one.
- The switch "Claude writes the draft" is off: your words go to the log as they are. The first line is the title.

### What the Notion entry has

- The title, the kind, the date, the status (`open` for a `Problem`, `solved` for a `Solution`).
- The body text.
- The selected code, if there was a selection.
- The output, only if it is evidence for the entry.
- The diff and the list of changed files.
- The checkpoint commit.

After you press Enter with words, the field closes immediately. The entry gets to Notion some seconds later.
You do not see the final text in Jade. Change it in Notion if it is wrong.

## The model

The draft comes from Claude Code in headless mode (`claude -p`, model `sonnet`). It uses the login of Claude
Code, and each draft uses your Claude subscription. It needs no API key.

- The call has no tools and no MCP servers, and it writes no session file.
- Jade finds `claude` on the `PATH` and in the usual install directories (`~/.claude/local`, `~/.local/bin`,
  nvm, Homebrew). The environment variable `JADE_CLAUDE` gives the path directly.
- If `claude` is not there or fails, Jade uses the local chat model, only while the local AI server is on.

The diff and the output go to Claude, and then to Notion. Do not make an entry while a secret is in the diff.

## Setup

A project is a directory. Each directory has its own Notion target and its own settings.

1. In Notion, make an internal integration at <https://www.notion.so/profile/integrations>. Copy its token.
2. In Notion, open the page or the database for this project. In its menu, select **Connections** and add
   the integration. Without this step, Notion answers "Could not find".
3. In Jade, open the project directory. Click the book icon in the top bar.
4. Paste the URL of the page or the database into the first field. Press Enter.
5. Paste the token into the second field. Press Enter. Do this one time only: the token is in the macOS
   keychain and applies to all projects.

The menu shows the state: `Synced`, a count of pages that wait, or the error from Notion.

The URL can point to one of two things:

- **A page.** Jade creates a database below it: `<directory name> dev log`. Each entry is one row.
- **A database.** Each entry is one row. Jade adds the columns that it does not have (`Date`, `Kind`,
  `Status`, `Files`, `Commit`) and does not change your columns or rows. The entry title goes into the title
  column that the database has.

Without a token or a URL, entries wait in `<workspace>/.jade/log.db`.

The token can also come from the environment: `export NOTION_TOKEN=<token>` in the shell that starts Jade.

### The journal (optional)

With `"journal": true` in `<workspace>/.jade/log.json`, a page URL gets no database. Jade adds each entry as
text at the end of the page and changes nothing else on it. This key has no effect on a database URL.

An entry in a journal page looks like this:

- A date heading, one time for each day.
- A heading with the time, the kind, and the title: `19:14 · Solution · KV cache kept old offsets`.
- One gray line of facts: the status, the files, the checkpoint.
- The body text.
- The output and the diff, each in a closed toggle. Click a toggle to see its code.

## Code checkpoints

Jade takes a checkpoint when you open the entry field. A checkpoint is a commit of the tracked files as they
are on disk (`git stash create`). Jade does not change the work tree, the index, or the stash list. Files
that git does not track are not in a checkpoint.

When the entry goes to the log, its checkpoint gets a ref, thus `git gc` keeps it:

```
git for-each-ref refs/jade/checkpoints
git diff refs/jade/checkpoints/<time>-entry refs/jade/checkpoints/<later time>-entry
```

In a workspace without git, an entry has no diff.

## Settings

The menu behind the book icon writes the settings of the open directory to `<workspace>/.jade/log.json`.
`~/.config/jade/log.json` has the same keys. It gives the values for a directory that has no file of its own.

| Key | Default | Function |
|---|---|---|
| `enabled` | `true` | The log is on for this project |
| `notionUrl` | `""` | The database, or the page that gets a database |
| `useModel` | `true` | Claude writes the draft and the final entry |
| `claudeTranscripts` | `true` | The draft reads the Claude Code sessions |
| `dictation` | `true` | macOS Dictation starts when the entry field opens |
| `journal` | `false` | For a page URL: add the entries to the page as text, with no database |

### Settings for one project

You can also edit `<workspace>/.jade/log.json` by hand. A key in this file replaces the global value for
this project only. All other keys keep the global value.

```json
{
  "notionUrl": "https://www.notion.so/Metal-LLM-0123456789abcdef0123456789abcdef"
}
```

A project with no log: `{ "enabled": false }`.

- Connect the Notion integration to each database or page that you use.
- Jade reads a file that you edit by hand when it opens the project. After a change, open the project again.
  A change in the menu applies immediately.
- If you change `notionUrl` after the first sync, Jade sends the subsequent entries to the new target.
  The old entries stay where they are. Jade does not move them.
- The token is the same for all projects.

## Limits

- An entry does not change after it goes to Notion.
- The first time Jade opens a project, it ignores the Claude Code sessions that are already there.
- The Claude Code session format is not a public interface. If it changes, the draft loses that context
  until `jade-log/src/transcript.rs` is updated.
- No screenshots.
