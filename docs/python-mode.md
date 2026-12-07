# Python files

Jade has no separate Python mode. When the active tab is a `.py` file, Build and Run operate on that file.

## What a `.py` file gets

| Function | Behavior |
|---|---|
| Syntax colors | The `tree-sitter-python` grammar (`.py` and `.pyi`). A `CamelCase` name shows as a type and an `UPPER_CASE` name shows as a constant |
| Indent | Refer to "Indent" below |
| Brackets and quotes | `(`, `[`, `{`, `"`, and `'` insert their closer. This applies to all languages |
| Diagnostics, completion, hover | A Python language server supplies them. Refer to "The language server" below |
| Ghost text | The model tier in the AI menu supplies it. Refer to "Ghost text" below |
| Structure tab | An outline of the classes, the functions, the methods, and the class attributes. Click a row to go to its line |
| Build | A syntax check of the file. A syntax error shows as a build error with its line |
| Run | The interpreter starts the file. No build is necessary first |
| Stop | Stops the interpreter |
| Project log | The output of a run is context for the draft of an entry (⌘L). Jade records nothing by itself |

Build compiles the file in memory. It writes no `__pycache__` directory.

Run uses the file as it is on disk. Save the file before you click Run.

## Indent

- One indent step is four spaces. A file that already indents with hard tabs keeps hard tabs.
- The Tab key inserts spaces to the next stop. Backspace in the indent removes one step.
- Enter after a line that ends with `:` adds one step.
- Enter after an open bracket adds one step. Enter between `(` and `)` puts the `)` on its own line.
- Enter after a `return`, `pass`, `break`, `continue`, or `raise` line removes one step.
- `else:`, `elif ...:`, `except ...:`, and `finally:` move one step out when you type the `:`.
- The third `"` of `"""` also inserts the three closing quotes.

## The language server

Jade does not include a Python language server. It starts the first of these that the machine has:

1. The path in the environment variable `JADE_PYTHON_LSP`.
2. `basedpyright-langserver`
3. `pyright-langserver`
4. `pylsp`

For each name, Jade looks in the `bin` directory of the project virtual environment, then on the `PATH`, then in
the usual install directories and `~/.local/bin`. To install one: `uv tool install basedpyright`.

The server starts when the first Python file opens. It supplies the error and warning underlines, the counts in
the top bar, completion, hover, signature help, and go-to-definition.

- With `pylsp`, pyflakes finds the problems. The style checks (pycodestyle, mccabe) are off.
- The server reads the packages of the project virtual environment (`.venv`, then `venv`).
- If the machine has no server, the Output panel shows one line and the editor has no diagnostics.

## Ghost text

Select the model tier in the AI menu (the sparkle button). The menu has three tiers:

- **Auto — by file type.** The default. Auto selects the model for each request from the file extension:
  pixie for Python, sprite for the rest. Case is not important.
- **pixie-100m.** A 100M model that Jade trained on Python, with a focus on AI and ML code. It serves all
  files.
- **sprite-100m.** A 100M model that Jade trained on C++ and Metal. It serves all files.

| File | Model with Auto |
|---|---|
| `.py`, `.pyi`, `.pyw` | pixie-100m |
| All other files, and a tab with no file | sprite-100m |

- One `llama-server` serves the two models. It loads a model when the first request for that model comes.
- If only one of the two GGUF files is on the machine, Auto uses that model for all files.
- If neither GGUF file is on the machine, Auto does not start. The AI menu shows the two paths and the two
  environment variables.
- If you select pixie-100m or sprite-100m and its GGUF is not on the machine, the AI menu shows the missing
  path.
- Jade requests ghost text for `.py` files. It does not request ghost text for `.pyi` and `.pyw` files.
- An `ai.json` from an older Jade that names a Qwen2.5-Coder tier (`fastest`, `fast`, `balanced`, `best`)
  loads as Auto.

Two environment variables move the GGUF files:

| Model | Default file | Variable |
|---|---|---|
| pixie-100m | `~/models/pixie-100m/pixie-100m-mw0.02-q8_0.gguf` | `JADE_PIXIE_MODEL` |
| sprite-100m | `~/models/sprite-100m/sprite-100m-v2-mw-q8_0.gguf` | `JADE_SPRITE_MODEL` |

## The interpreter

Jade uses the first of these that exists:

1. The path in the environment variable `JADE_PYTHON`.
2. `<workspace>/.venv/bin/python`.
3. `<workspace>/venv/bin/python`.
4. The first `python3` on the `PATH`, then in the usual install directories.

The file runs from the workspace directory. A file outside the workspace runs from its own directory.

## A failed run

- The output panel shows the traceback.
- If the traceback has a frame in the active file, the editor marks that line.
- The frame is the last one that is in the project. Frames in `.venv`, `venv`, and `site-packages` do not
  count.
- The project log does not record the failure. Press ⌘L to make an entry; the traceback is then context for
  the draft.

## Telemetry

A Python file can send scalars to the charts. Print the same lines that the C++ macros print, for example
`print(f"__JADE_SCALAR|loss|{step}|{loss}|{time.time()}")`. Refer to `rust/crates/jade-build/src/parse.rs` for the formats.

Jade does not put its memory interposer or its Metal probe into the interpreter. Thus the memory bar and the
buffer views stay empty for a Python run.

## Limits

- No debugger. The Debug button shows a message.
- The language server is not part of Jade. A machine without one has no diagnostics and no completion.
- No arguments for the file, and no selection of the interpreter in the app.
- "Run with tracking" starts a normal run.
- Explain has no outline for a Python file.
