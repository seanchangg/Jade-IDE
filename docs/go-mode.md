# Go files

Jade has no separate Go mode. When the active tab is a `.go` file, Build and Run operate on the package of that
file.

## What a `.go` file gets

| Function | Behavior |
|---|---|
| Syntax colors | The `tree-sitter-go` grammar (`.go` only). The grammar marks the type names, so Jade uses no name rule. The builtins, for example `len` and `make`, show as functions |
| Indent | Refer to "Indent" below |
| Brackets and quotes | `(`, `[`, `{`, `"`, and `'` insert their closer. This applies to all languages. A backtick does not insert a closer |
| Format | `gofmt` formats the file at each ⌘S. Refer to "Format" below |
| Diagnostics, completion, hover | `gopls` supplies them. Refer to "The language server" below |
| Ghost text | AI suggestions show at the caret, as in a C++ file |
| Structure tab | An outline of the types, the functions, and the methods. A method shows at the top level with its receiver, for example `Point.Norm`. Struct fields and interface methods show below their type. Click a row to go to its line |
| Build | `go build` on the package of the file (`go test -c` for a test file). A compiler error shows as a build error with its line and column |
| Run | Build, then the program starts. Refer to "Build and Run" below |
| Stop | Stops the program. During a build, Stop cancels the run after the build. The `go` command continues to its end |
| Project log | The output of a build or a run is context for the draft of an entry (⌘L). Jade records nothing by itself |

## Build and Run

Build runs `go` in the directory of the file. The output panel shows the `go` command and each line of its messages. The result depends on the
file:

| The active file | Build | Run |
|---|---|---|
| `package main` in a module | `go build -o <exe> .`: all the files of the package | Starts the program |
| `package main` with no `go.mod` | `go build -o <exe> <files>`: the `package main` files of the directory | Starts the program |
| A file with `//go:build ignore` | `go build -o <exe> <file>`: only that file, also in a module | Starts the program, if the file is `package main` |
| `*_test.go` | `go test -c -o <exe> .`: the test binary of the package | Runs all the tests of the package with `-test.v` |
| Other package | `go build .`: a check of the package. There is no executable | The status line says that there is no program to run |

- The module of a file is the nearest directory with a `go.mod` file, at the file or above it.
- A test file and a package that is not `main` need a `go.mod` file. Without one, the `go` message shows as a
  build error at line 1.
- `go test -c` also does the `go vet` checks. A vet problem stops the build of the test binary.
- The executable goes to `$TMPDIR/jade-go/<hash>/`. Each package directory has its own `<hash>`. The project
  gets no new files.
- Run always builds first. The Go build cache makes a build with no changes fast.
- A program runs from the directory of its module. A file with no module runs from the workspace directory, or
  from its own directory when it is outside the workspace.
- A test binary runs from the directory of its package, as `go test` does.

Build and Run use the files as they are on disk. Save the file before you click Run.

## Indent

- One indent step is one hard tab, as `gofmt` writes it.
- The Tab key inserts a hard tab. Tab over a selection of more than one line indents each line. ⇧Tab removes
  one step.
- Enter after `{`, `(`, or `[` adds one step. Enter between `{` and `}` puts the `}` on its own line.
- A `}` that you type at the start of a line aligns with the line of its `{`.
- `gofmt` corrects the indent at each save.

## Format

⌘S runs the buffer through `gofmt` before the write. Go has one format, so there is no style choice and no
configuration file.

- The format is one undo step.
- The caret stays after the same code. Jade counts the characters before the caret that are not white space.
- If `gofmt` finds a syntax error, the status line shows its message with the line and the column. Jade saves
  the file as you typed it.
- If the machine has no `gofmt`, the status line says so one time. Jade saves the file as you typed it.
- The Format item of the status bar does not show for a Go file. Its style choice does not apply to `gofmt`.

## The language server

Jade does not include a Go language server. It starts the first of these that the machine has:

1. The path in the environment variable `JADE_GO_LSP`.
2. `gopls` in the directories where `go install` puts programs: `$GOBIN`, then `bin` in each `$GOPATH`
   directory, then `~/go/bin`.
3. `gopls` on the `PATH`, then in the usual install directories and `~/.local/bin`.

To install it: `go install golang.org/x/tools/gopls@latest`.

The server starts when the first Go file opens. It supplies the error and warning underlines, the counts in
the top bar, completion, hover, signature help, and go-to-definition.

- Completion offers only the packages that the file already imports (`completeUnimported` is off). An item
  from another package needs an import edit, and the editor applies only the main edit of a completion.
- A function from the list inserts `name()` without its parameter names (`usePlaceholders` is off).
- Hover text has no links (`linksInHover` is off).
- Completion opens after `.` and while you type a name. The C++ trigger characters `:`, `>`, `<`, `"`, and
  `/` do not apply.
- If the machine has no server, the Output panel shows one line with the install command. The editor then has
  no diagnostics.

## The toolchain

Jade uses the first `go` command of these that exists:

1. The path in the environment variable `JADE_GO`.
2. The first `go` on the `PATH`, then in the usual install directories and `~/.local/bin`.
3. `go` in `/usr/local/go/bin`, the install directory of the official Go package.

`gofmt` comes from the directory of that `go` command. If it is not there, Jade looks in `/usr/local/go/bin`,
then on the `PATH` and in the usual install directories. Jade looks for `gofmt` one time for each start.

Jade reads `JADE_GO`, `JADE_GO_LSP`, `GOBIN`, and `GOPATH` from its own environment. An app that starts from
the Dock or the Finder does not get the variables of your shell.

If the machine has no `go` command, Build shows the error "No go command found. Install Go, or point JADE_GO at
one."

## A failed run

- The output panel shows the panic trace.
- If the trace has a frame in the active file, the editor marks that line.
- The frame is the first one in the trace that is in the active file. A symbolic link in the path of the
  workspace does not prevent the match.
- A failed test has no panic. The editor marks the first failure line (`sum_test.go:7: message`) that is in the
  active file.
- The project log does not record the failure. Press ⌘L to make an entry. The panic trace is then context for
  the draft.

## Telemetry

A Go program can send scalars to the charts. Print the same lines that the C++ macros print, for example
`fmt.Printf("__JADE_SCALAR|loss|%d|%g|%d\n", step, loss, time.Now().Unix())`. Refer to
`rust/crates/jade-build/src/parse.rs` for the formats.

Print the lines to stdout. Jade does not read a `__JADE_SCALAR` line on stderr, and the `log` package writes to
stderr.

Jade does not put its memory interposer or its Metal probe into a Go program. The Go runtime has its own
allocator, so the malloc interposer does not see the memory of the program. Thus the memory bar and the buffer
views stay empty for a Go run.

## Limits

- No debugger. The Debug button shows a message.
- `gopls` is not part of Jade. A machine without it has no diagnostics and no completion.
- Completion offers only the packages that the file already imports. The editor and `gofmt` do not add an
  import. Write the `import` line yourself.
- No arguments for the program. A test binary gets only `-test.v`, so all the tests of the package run.
- "Run with tracking" starts a normal run.
- Explain has no outline for a Go file.
- The Structure tab does not show constants or package variables.
- `go.mod` and `go.work` get no colors.
