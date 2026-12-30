# Jade — Instances window

Status: built, 2026-12-30.
Owner: Sean.
Related: `docs/jade-feature-inventory.md` §5.8 (debug panel), §8.1 (build
pipeline), §8.4 (debug driver).

## 1. Purpose

A distributed program needs many processes at the same time. The RUN and DEBUG
panels hold one program, so they cannot test it. The Instances window holds
many programs. Each one has its own pane, its own terminal, and, in debug mode,
its own debugger.

## 2. How to use it

1. Open the window: the menu next to Run, then "Instances…". The button in the
   header of the terminal panel opens it too.
2. Select the program of the pane: a C or C++ file, or a terminal command.
3. Type the flags in the row below the program.
4. Select Run or Debug.
5. Click "Add instance" for each more program. The new pane gets the program,
   the flags, and the mode of the pane in front.
6. Click "Launch all".

The flags can have two marks. `{i}` is the number of the pane, from 0. `{n}` is
the number of panes. Thus one line is correct in each pane:

```
--world-size {n} --name node{i}
```

A pane that did not start yet shows the line with the numbers in it.

Words of the form `NAME=value` at the front of the line go to the environment
of the program. Before the flags of a file, the name must have capital letters.

### 2.1 Keys

| Key | Function |
|---|---|
| ⌘R / ⌘⇧R | Start the program of the pane / of all panes |
| ⌘. / ⌘⇧. | Stop the program of the pane / of all panes |
| F5, F10, F11, ⇧F11 | Continue, step over, step into, step out |
| ⌘F5, ⌘F10 | Continue or step each paused program |
| Ctrl-C | In debug mode: pause the program |
| ⌘T | Add a pane in the largest place |
| ⌘D / ⌘⇧D | Split the pane: right / down |
| ⌘W | Close the pane |
| ⌘⌥ arrow | Go to the pane on that side |
| ⌘⇧↩ | Zoom the pane |
| ⌘L / ⌘P | Edit the flags / select the program |
| Tab | In the flags: go to the flags of the next pane |

## 3. What a pane starts

| Program | Run | Debug |
|---|---|---|
| File | Jade builds the file, then starts its program | The same, below LLDB |
| Command | The shell of the user gets the text | LLDB starts the first word as the program |

A command in debug mode has no shell. Thus `&&`, `|`, and `*` have no special
function there. LLDB needs a program file, not a script.

A command with no text in run mode gives a shell.

### 3.1 The build

`jade_build::BuildEngine::build_instance` makes the program with `-g -O0`.

- Panes with the same file share one build.
- The output goes to a cache folder, not to the source folder. A Build of the
  main window does not replace a program that runs here.
- If a `CMakeLists.txt` has a target with the file, CMake builds that target.
- If not, clang++ compiles the file by itself. The includes give the
  frameworks for the linker.
- A folder with a Metal shader uses the build of the main window.

## 4. Debug mode

- The breakpoints are those of the editor. A breakpoint applies to each
  debugger. A change applies to the programs that run.
- A stop shows the frames and the variables in the lower part of the pane. The
  editor goes to the line of the pane in front.
- A stop in one pane does not stop the other panes. "Continue all" and
  "Step all" apply to each paused program.
- The program uses the terminal of its pane, so it can read the keyboard.

### 4.1 The matrix view

The grid button next to a variable shows its memory as numbers. The DEBUG panel
of the main window has the same button.

The view accepts a pointer, an array, a `std::vector`, a `std::array`, and a
Metal buffer. For a struct with one buffer, it shows that buffer. The
expression field accepts other expressions, for example `matrix.matrix`.

Jade finds the number type and the shape in this order:

1. The values that the user sets.
2. The C++ type.
3. Members or variables with the names `rows` and `cols`, if they agree with
   the size of the buffer.
4. A guess from the bytes.

One view reads 8 MiB at most. It reads the buffer again at each stop. All
colors are one ink: a larger number has a stronger wash.

### 4.2 The permission of macOS

macOS lets a debugger control a program only after an approval. If Developer
mode is off, macOS shows a password dialog. Jade starts the debuggers one after
the other, so the dialog of the first one comes before the others start.

This command turns Developer mode on, and the dialog does not come again:

```
sudo DevToolsSecurity -enable
```

## 5. What stays

The panes, the programs, the flags, and the modes go to the settings of the
workspace (`instances` in `workspace.json`). The programs do not stay: they
end when the window closes.

## 6. Code

| Part | File |
|---|---|
| State, start, and stop | `rust/crates/jade/src/instances.rs` |
| Window | `rust/crates/jade/src/panels/instances_view.rs` |
| Controls for both debug views | `rust/crates/jade/src/debug_control.rs` |
| Matrix: numbers / drawing | `rust/crates/jade/src/matrix.rs`, `rust/crates/jade/src/panels/matrix_view.rs` |
| Build | `rust/crates/jade-build/src/instance.rs`, `rust/crates/jade-build/src/includes.rs` |
| Debugger | `rust/crates/jade-debug/src/` |

## 7. Tests

`cargo test -p jade instances` starts real programs, but no debugger. The live
debugger tests need a person at the Mac, because of the password dialog:

```
cd rust
JADE_LLDB_LIVE=1 cargo test -p jade-debug --test integration -- --nocapture --test-threads=1
JADE_LLDB_LIVE=1 cargo test -p jade four_debuggers -- --nocapture
```
