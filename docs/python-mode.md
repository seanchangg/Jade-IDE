# Python files

Jade has no separate Python mode. When the active tab is a `.py` file, Build and Run operate on that file.

## What a `.py` file gets

| Function | Behavior |
|---|---|
| Syntax colors | The `tree-sitter-python` grammar (`.py` and `.pyi`) |
| Indent | A line that ends with `:` indents the next line one step |
| Build | A syntax check of the file. A syntax error shows as a build error with its line |
| Run | The interpreter starts the file. No build is necessary first |
| Stop | Stops the interpreter |
| Project log | A failed check or a failed run opens an incident, as for a compiled program |

Build compiles the file in memory. It writes no `__pycache__` directory.

Run uses the file as it is on disk. Save the file before you click Run.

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
- The incident in the project log gets the last line of the traceback as its title, for example
  `ValueError: bad`. It gets the file and the line of the last frame that is in the project. Frames in
  `.venv`, `venv`, and `site-packages` do not count.

## Telemetry

A Python file can send scalars to the charts. Print the same lines that the C++ macros print, for example
`print(f"__JADE_SCALAR|loss|{step}|{loss}|{time.time()}")`. Refer to `rust/crates/jade-build/src/parse.rs` for the formats.

Jade does not put its memory interposer or its Metal probe into the interpreter. Thus the memory bar and the
buffer views stay empty for a Python run.

## Limits

- No debugger. The Debug button shows a message.
- No language server: no completion, no diagnostics while you type, no go-to-definition.
- No arguments for the file, and no selection of the interpreter in the app.
- "Run with tracking" starts a normal run.
- Explain has no outline for a Python file.
