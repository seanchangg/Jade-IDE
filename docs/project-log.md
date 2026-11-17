# Project log

Jade records what happens in a workspace. Notion shows it. Jade has no log panel.

## What Jade records

| Source | Entry in Notion |
|---|---|
| A failed Build, Run, or Debug, and the run that fixed it | One `Incident` entry: the error, the output, the attempts, the time, the fix diff |
| A quick note (⌘L) | One `Milestone`, `Note`, `Problem`, or `Solution` entry, with the diff from the last checkpoint |
| A Claude Code session of the workspace | One `Chat` entry: the questions and the start of each answer |
| Each work day | One `Day` entry: the count of builds, runs, and failures, and the active time (database only) |

A question to Claude Code that you ask while an incident is open goes into the incident entry.

## Setup

A project is a directory. Each directory has its own Notion target and its own settings.

1. In Notion, make an internal integration at <https://www.notion.so/profile/integrations>. Copy its token.
2. In Notion, open the database or the page for this project. In its menu, select **Connections** and add
   the integration. Without this step, Notion answers "Could not find".
3. In Jade, open the project directory. Click the book icon in the top bar.
4. Paste the URL of the database or the page into the first field. Press Enter.
5. Paste the token into the second field. Press Enter. Do this one time only: the token is in the macOS
   keychain and applies to all projects.

The menu shows the state: `Synced`, a count of pages that wait, or the error from Notion.

The URL can point to one of two things:

- **A page.** Jade creates a database below it: `<directory name> dev log`. Each entry is one row.
- **A database.** Each entry is one row. Jade adds the columns that it does not have (`Date`, `Kind`,
  `Status`, `Notable`, and others) and does not change your columns or rows. The entry title goes into the
  title column that the database has.

### The database

The Notion API cannot make a view. Add a view with the filter `Notable is checked` by hand.

### The journal (optional)

With `"journal": true` in `<workspace>/.jade/log.json`, a page URL gets no database. Jade adds each entry as
text at the end of the page and changes nothing else on it. This key has no effect on a database URL.

An entry in a journal page looks like this:

- A date heading, one time for each day.
- A heading with the time, the kind, and the title: `19:14 · Incident · Undeclared identifier`.
- One gray line of facts: the status, the attempts, the time, the files, the checkpoint.
- The text: your note, or the problem and the solution, and the questions that you asked Claude.
- The error, the output, and the fix diff, each in a closed toggle. Click a toggle to see its code.

A journal has no filter. Thus it gets only the notable entries, and the entries that got no answer to the
"Log this?" prompt (status `review`). It gets no `Day` entries.

Without a token or a URL, Jade continues to record. The pages wait in `<workspace>/.jade/log.db`.

The token can also come from the environment: `export NOTION_TOKEN=<token>` in the shell that starts Jade.

## Quick note

Press ⌘L from the editor or the terminal. The toolbar has a button for the same function.

- Type, or start macOS Dictation and speak.
- Tab changes the kind. Enter saves. ⇧Enter adds a line. Esc cancels.
- If you select code before you press ⌘L, the page includes the selection.

## How Jade decides

A failure with the same error adds one attempt to the open incident. A passing run closes it. Then:

1. Jade keeps the incident if the process ended with a signal, or after 3 attempts, or after 10 minutes.
2. Jade discards the incident if it had one attempt, closed in less than 2 minutes, and the fix is 3 lines or less.
3. For all other incidents, the local chat model decides and writes the title and the summary.

The model decides only while the local AI server is on. Jade does not start the server for a decision. If the
model gives no answer in 60 seconds, or the answer is `unsure`, Jade shows the "Log this?" prompt.

- Click **Keep** or **Skip**, or press ⌘⇧K or ⌘⇧J.
- After 30 seconds with no answer, the page goes to Notion with `Notable` not checked and the status `review`.

A Stop click is not a failure.

## Code checkpoints

Jade takes a checkpoint when an incident opens, when it closes, and at each note. A checkpoint is a commit of
the tracked files as they are on disk (`git stash create`). Jade does not change the work tree, the index, or
the stash list. Files that git does not track are not in a checkpoint.

Each checkpoint has a ref, thus `git gc` keeps it:

```
git for-each-ref refs/jade/checkpoints
git diff refs/jade/checkpoints/<time>-open refs/jade/checkpoints/<time>-fix
```

In a workspace without git, the page has the 20 lines each side of the error line.

## Settings

The menu behind the book icon writes the settings of the open directory to `<workspace>/.jade/log.json`.
`~/.config/jade/log.json` has the same keys. It gives the values for a directory that has no file of its own.

| Key | Default | Function |
|---|---|---|
| `enabled` | `true` | Record at all |
| `notionUrl` | `""` | The database, or the page that gets a database |
| `useModel` | `true` | Let the local model decide and write titles |
| `claudeTranscripts` | `true` | Read the Claude Code sessions |
| `transcriptBackfill` | `false` | Also make pages from the sessions that are older than the first start |
| `journal` | `false` | For a page URL: add the entries to the page as text, with no database |

### Settings for one project

You can also edit `<workspace>/.jade/log.json` by hand. A key in this file replaces the global value for
this project only. All other keys keep the global value.

A project with its own Notion page, and with pages from its old Claude Code sessions:

```json
{
  "notionUrl": "https://www.notion.so/Metal-LLM-0123456789abcdef0123456789abcdef",
  "transcriptBackfill": true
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

- Hardware mode and the embedded upload step are not recorded. Embedded builds are.
- An entry does not change after the first push. Only a `Day` row in a database gets updates.
- The Claude Code session format is not a public interface. If it changes, `Chat` pages stop until
  `jade-log/src/transcript.rs` is updated.
- No screenshots.
