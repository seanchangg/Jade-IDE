# Jade — Embedded mode

Status: draft, 2026-10-20.
Owner: Sean.
Related: `docs/jade-feature-inventory.md` §8.1 (build pipeline), §8.5 (LSP),
§5.2 (terminal), §5.3 (memory bar), §5.4 (runtime panel).

## 1. Purpose

Jade builds and runs host programs through CMake and clang++. A microcontroller
project cannot use that path. The compiler is a cross compiler, the output is a
flash image, and "run" means "write the image to a board and read its serial
port".

Embedded mode adds that path. It covers the two ecosystems a hobbyist or a
researcher meets first:

- Arduino. One sketch folder, one board from a core, build and upload with
  `arduino-cli`. Covers ESP32, AVR, RP2040, STM32, SAMD, and every other core
  that the Arduino board manager serves.
- ESP-IDF. Espressif's own SDK. A CMake project with Kconfig, build, flash,
  and monitor with `idf.py`. Covers every Espressif chip.

The mode is not tied to one board. A board is a setting. The first test
fixture is the Cerelog ESP-EEG V1, because it is on the desk. Appendix A holds
its facts. Nothing in the engine refers to it.

## 2. Model

### 2.1 Three objects

| Object | Meaning | Source of truth |
|---|---|---|
| Driver | The tool chain that builds and flashes. `arduino` or `idf`. | Project detection, §3.1 |
| Board | The target. An Arduino FQBN such as `esp32:esp32:esp32da`, or an IDF chip target such as `esp32s3`. | workspace.json |
| Port | The serial link to the board. A `/dev/cu.*` path on macOS. | workspace.json, or auto-detect |

### 2.2 Driver interface

One Rust trait in `jade-build`. Each driver implements it. The engine and the
UI talk to the trait only.

```rust
pub trait EmbeddedDriver: Send + Sync {
    fn id(&self) -> &'static str;                       // "arduino" | "idf"
    fn detect(root: &Path) -> Option<PathBuf>;          // project root, if this driver owns it
    fn tool_status(&self) -> ToolStatus;                // Found { version } | Missing { install_hint }
    async fn boards(&self) -> Vec<BoardEntry>;          // catalog for the picker
    async fn board_options(&self, board: &str) -> Vec<BoardOption>;
    async fn build(&self, req: &EmbeddedRequest, out: &OutputSink) -> BuildResult;
    async fn upload(&self, req: &EmbeddedRequest, out: &OutputSink) -> Result<(), UploadError>;
    fn monitor_command(&self, req: &EmbeddedRequest) -> Command;
    fn config_command(&self, req: &EmbeddedRequest) -> Option<Command>;   // idf: menuconfig
    fn compile_commands_dir(&self, root: &Path) -> PathBuf;
    fn size_report(&self, req: &EmbeddedRequest) -> Option<SizeReport>;
}
```

`EmbeddedRequest` carries the project root, the active file, and the settings
from §3.2. `BuildResult` is the existing type: `executable` holds the `.elf`,
`project_root` holds the project root. `SizeReport` is new: flash used, flash
total, RAM used, RAM total, in bytes.

### 2.3 Settings

Per workspace, in `<root>/.jade/workspace.json`, under one key of the `ui`
object that holds the rest of the Jade state:

```json
"embedded": {
  "driver": "arduino",
  "board": "esp32:esp32:esp32da",
  "boardOptions": { "UploadSpeed": "115200" },
  "port": "/dev/cu.usbserial-110",
  "monitorBaud": 115200
}
```

- `driver` is set by detection. The user can override it.
- `board` is the FQBN for Arduino or the chip target for IDF.
- `boardOptions` holds the driver's menu options. For Arduino these are the
  Tools menu entries, for example `UploadSpeed`, `FlashSize`, `PartitionScheme`.
  For IDF the key is empty and the options live in `sdkconfig`.
- `port` empty means auto-detect on each upload.
- `monitorBaud` is the serial monitor rate. It is separate from the upload rate.

Global, in `jade-config.json`: `idfPath`, the ESP-IDF install directory.
Default: `$IDF_PATH`, then `~/esp/esp-idf`. `arduinoCli` is found on `$PATH`.

## 3. Software

### 3.1 Project detection

Detection runs before the host CMake path. The order matters, because an IDF
project also has a CMakeLists.txt.

1. Walk up from the active file, at most 8 levels, stop at $HOME or /.
2. IDF: the directory holds `CMakeLists.txt` that contains the text
   `project.cmake`, or holds `sdkconfig` or `sdkconfig.defaults`.
3. Arduino: the directory holds `sketch.yaml`, or holds `<dir name>.ino`.
4. The first match wins. That directory is the project root.

If no rule matches, the engine runs the existing host path with no change.
Host projects are not affected.

### 3.2 Tool discovery

| Tool | Lookup | If absent |
|---|---|---|
| arduino-cli | `$PATH` | Build output shows `brew install arduino-cli`. Build stops. |
| Arduino cores | `arduino-cli core list` | Board picker offers `arduino-cli core install <id>` for the missing core. |
| ESP-IDF | `idfPath` setting, `$IDF_PATH`, `~/esp/esp-idf` | Build output shows the Espressif install page. Build stops. |
| IDF tool chain | `<idfPath>/export.sh` | Jade sources it in a login shell and captures the environment once per session. |
| clangd | `$PATH`, `/usr/bin/clangd` | LSP off, as today. |

Jade shares the Arduino data directory `~/Library/Arduino15` with the Arduino
IDE. One tool chain serves both.

### 3.3 Board catalog

The BOARD section in the runtime panel has a picker with search, in the same
style as the COUNTERS section. The catalog comes from the driver:

- Arduino: `arduino-cli board listall --format json`. Each row has a name, an
  FQBN, and the core. Boards from cores that are not installed appear grey with
  an install action.
- IDF: `idf.py --list-targets`. Each row is a chip.

After a board is chosen, `board_options` fills the options table. For Arduino
this is `arduino-cli board details --fqbn <fqbn> --format json`. Each option
shows as a dropdown. The chosen values save to `boardOptions`.

### 3.4 Port detection

Both drivers share one port scanner. It runs
`arduino-cli board list --format json` when arduino-cli exists, because that
command lists every serial port with its USB VID and PID and any matched board.
Otherwise it lists `/dev/cu.*` and reads the VID and PID through IOKit.

The PORT picker shows every port with its USB description. Auto-detect picks:

1. The port whose matched board equals the chosen board.
2. Else the only USB serial port.
3. Else nothing. The upload stops and lists the candidates.

The scanner runs when the panel opens and when the user presses Detect. It
does not poll.

### 3.5 Build

Build directory: `<root>/.jade-build` for Arduino. `<root>/build` for IDF,
because `idf.py` and its monitor expect that name.

Arduino:

```
arduino-cli compile --fqbn <board> --board-options <k>=<v>,... \
  --build-path <root>/.jade-build --warnings default <root>
```

IDF, with the exported environment:

```
idf.py -C <root> set-target <board>     # only when the target changed
idf.py -C <root> build
```

The engine streams merged stdout and stderr to the `OutputSink`, as the CMake
path does. Both drivers write `compile_commands.json` into the build
directory.

### 3.6 Upload

Arduino:

```
arduino-cli upload --fqbn <board> -p <port> --input-dir <root>/.jade-build <root>
```

IDF:

```
idf.py -C <root> -p <port> flash
```

Before the upload, the engine stops any monitor it started for this
workspace. One process owns a serial port at a time.

Upload failures are not compiler diagnostics. The engine maps the common
esptool and avrdude messages to one line each:

| Tool text contains | Jade message |
|---|---|
| `Resource busy` | Another program holds `<port>`. Close the Arduino IDE, a serial monitor, or a script that reads the board. |
| `Failed to connect` | The board did not enter download mode. Check the cable and the port. Some boards need the BOOT button. |
| `No such file or directory` with the port path | `<port>` is not present. Reconnect the board, then press Detect. |
| `A fatal error occurred: ... timed out` | The upload speed is too high for this board. Lower `UploadSpeed`. |

### 3.7 Upload semantics

For an embedded project, the action bar shows one Upload button in place of
Build and Run. The host Run action and the Upload button start the same job.
Upload means:

1. Build. Stop on failure.
2. Stop the previous monitor.
3. Upload.
4. Start the monitor in a terminal instance named `monitor <port>`.

Arduino monitor: `arduino-cli monitor -p <port> -c baudrate=<monitorBaud>`.
IDF monitor: `idf.py -C <root> -p <port> monitor`. The IDF monitor decodes
panic backtraces against the `.elf`, so Jade keeps it instead of a generic one.

Telemetry sockets, dylib injection, sanitizers, coverage, and the `__JADE_*`
line protocol do not apply. The engine returns a `RunResult` with exit code 0
after the upload. The monitor runs until the user stops it or runs again.

Three more actions sit in the BOARD section:

- Build. Step 1 alone. It checks the sketch with no board on the port.
- Upload only. Steps 2 to 4 without a build. Useful after a build with no edit.
- Configure. IDF only. Opens `idf.py menuconfig` in a terminal instance. The
  TUI needs a real PTY, which jade-term provides.

### 3.8 Error parsing

Both drivers use GCC. Diagnostics have the form
`file:line:col: error|warning|note: message`. The existing regex in
`jade-build/src/parse.rs` matches them. Two rules:

- A path that points at a `.ino` file is correct. arduino-cli maps the
  generated `.ino.cpp` back to the sketch with `#line` directives.
- A path under the tool chain, such as `~/Library/Arduino15` or `idfPath`, is
  read-only. The editor shows the diagnostic but does not open the file on
  click.

### 3.9 Memory bar

The memory bar shows host heap events today. For an embedded project it shows
the static size report instead. This fits the bar's purpose and needs no new
panel.

- Arduino prints two lines after a build: `Sketch uses N bytes (P%) of program
  storage space. Maximum is M bytes.` and `Global variables use N bytes (P%) of
  dynamic memory`. The driver parses them into a `SizeReport`.
- IDF: `idf.py size --format json` after the build.

The bar shows two meters, flash and RAM, with used and total bytes. Live heap
through the monitor is a later pass.

### 3.10 LSP

Jade spawns clangd once per workspace. For an embedded project the spawn adds
`--compile-commands-dir=<build dir>` and `--query-driver=<tool chain bin>/*`.
The query-driver flag lets clangd ask the cross compiler for its system
include paths, which fixes unknown headers such as `freertos/FreeRTOS.h`.

The compile database exists before the first build. When detection finds a
project with a board and no `compile_commands.json`, the app runs a database
job in the background:

- Arduino: `arduino-cli compile --only-compilation-database --fqbn <board>
  --build-path <root>/.jade-build <root>`. This writes the database and the
  preprocessed sketch in about 6 seconds, and compiles nothing.
- IDF: `idf.py -C <root> reconfigure`, or `set-target` when the target
  changed, because both run the CMake configure step that writes the database.

The job runs again when the user chooses another board. No build or upload
starts while the job runs, because both write the build directory. The BOARD
section shows "Wait: the header index is in progress". When the job ends and
clangd started without the database, clangd restarts. Without a board the
job cannot run, and the build output says once: "clangd: choose a board in
the BOARD section to index the target headers."

The `.ino` extension maps to language id `cpp`. arduino-cli compiles a copy of
the sketch, `<build>/sketch/<name>.ino.cpp`, with `#include <Arduino.h>` on
top, so its database has no command for the `.ino` file. After each database
job and each build, the Arduino driver adds one entry per `.ino` file in the
sketch folder. The entry is the command of the copy with these changes:

- The `@file` response files expand in place.
- `-c`, `-MMD`, and `-o <object>` go.
- Flags that clang rejects go: each `-m*` flag other than `-mmcu=`, `-mcpu=`,
  `-march=`, `-mthumb`, `-mfloat-abi=`, `-mfpu=`, and `-mabi=`, plus
  `-fstrict-volatile-bitfields` and `-fno-tree-switch-conversion`. clangd
  reports each unknown flag as an error on line 1 of the file.
- The source becomes `-x c++ -include Arduino.h <name>.ino`.
- An `xtensa-*` compiler gets `--target=riscv32-unknown-elf`. clang has no
  Xtensa target. For the host target, the `IRAM_ATTR` section attribute is an
  error and `int` and pointers have the wrong size. The RISC-V ELF target is
  a 32-bit little-endian target that clang knows, and clang parses only.

With this entry, clangd resolves `pinMode`, `hw_timer_t`, `IRAM_ATTR`, and
the FreeRTOS types, and the completion popup lists the Arduino API. The
engine does not rewrite the sketch. The headless check is
`cargo run -p jade -- --smoke embedded-index <sketch dir>`, then
`clangd --check=<sketch>.ino --compile-commands-dir=<sketch>/.jade-build
--query-driver='~/Library/Arduino15/packages/*/tools/*/*/bin/*'`.

### 3.11 Runtime panel

New BOARD section, visible only for embedded projects:

| Row | Control |
|---|---|
| Driver | Badge, `arduino` or `idf`, with the tool version or a red "missing" and the install hint |
| Board | Picker with search and a core install action |
| Options | One dropdown per board option, Arduino only |
| Port | Picker with USB descriptions and a Detect button |
| Monitor baud | Number field |
| Actions | Build, Upload only, Monitor, Configure (IDF) |

Edits save to workspace.json with the existing debounce.

For an embedded project the runtime sidebar shows the BOARD section alone.
The COUNTERS, TRACE, SPEED, MEMORY, HOTSPOTS, BENCHMARKS, and HISTORY
sections, and the TRAINING and TELEMETRY panels below them, read the host
probe. A target board has no probe, so they stay out.

### 3.12 Out of scope for the first pass

- ASM view. `<tool chain>-objdump -d` on the `.elf` fits the existing asm
  module. The tool name depends on the chip: `xtensa-esp32-elf`,
  `riscv32-esp-elf`, `avr`, `arm-none-eabi`.
- Debug panel. ESP32-S3 and C3 have a built-in USB JTAG, and OpenOCD plus
  GDB would fit jade-debug. Older ESP32, AVR, and most hobby boards have no
  debug link.
- A Jade-native serial monitor with a baud selector, hex view, and DTR and RTS
  buttons. The CLI monitors are enough for text output.
- PlatformIO as a third driver. The trait allows it.
- Library management. `arduino-cli lib install` and the IDF component manager
  run from the terminal for now.
- Tool chain install from inside Jade. Jade shows the command.

### 3.13 Action bar

An embedded project gets its own action bar:

| Control | Action |
|---|---|
| Files, Terminal | The host toggles, unchanged |
| Board | Opens the runtime sidebar, which holds the BOARD section |
| Diagnostic pills | Unchanged; they list the clangd diagnostics |
| Upload | Build, upload, monitor (§3.7). The label reads "Building…", "Uploading…", or "Indexing…" while a job runs |
| Stop | Stops the monitor and the job output |
| AI, theme, open folder | Unchanged |

The bar does not show ASM, CLion, Debug, the Markdown preview, the flow
view, or the Run menu. ⌘⇧A reports "ASM does not apply to an embedded
project" in the output. Debug reports the same for its own name.

## 4. First pass acceptance test

One test defines done. It uses the Arduino driver and the board on the desk.
The IDF driver gets its own test in the second pass, with the IDF
`hello_world` example on the same board.

1. Open `~/projects/arduino/sketch_oct20a` in Jade with the board on USB.
2. The runtime panel shows BOARD. Driver reads `arduino` with a version.
   Board reads `ESP32 Wroom DA Module`. Port reads `/dev/cu.usbserial-110`
   after Detect.
3. Press Run.
4. The build output shows the compile lines, the size lines, the esptool
   write lines, then `Hard resetting via RTS pin`.
5. The memory bar shows the flash and RAM meters with non-zero values.
6. The LED on GPIO 17 blinks at 1 Hz within 5 seconds of the reset.
7. A terminal instance named `monitor /dev/cu.usbserial-110` is open.

A second check guards the error path: change `17` to `LED_BUILTIN` in the
sketch and press Build. The editor shows a red diagnostic on line 7 of
`sketch_oct20a.ino` with the text `'LED_BUILTIN' was not declared in this
scope`. Run does not upload.

## 5. Open questions

- Does the host Build shortcut map to embedded Build, and does Run map to
  build plus upload plus monitor? The first pass says yes to both.
- Should the board picker read the Arduino IDE's `arduino-cli.yaml` for extra
  board manager URLs? The first pass reads it when the file exists.

## Appendix A. First test fixture: Cerelog ESP-EEG V1

These facts explain the values in §4. The engine does not depend on them.

| Item | Value |
|---|---|
| Module | ESP32-WROOM-DA, dual core Xtensa LX6, 4 MB flash |
| Arduino FQBN | `esp32:esp32:esp32da`. Not `esp32:esp32:esp32`, which defines `LED_BUILTIN` as GPIO 2. The Wroom DA entry defines no `LED_BUILTIN`. |
| IDF target | `esp32` |
| USB serial chip | CH340, VID 0x1A86, PID 0x7523. macOS 15 and later has the driver. |
| macOS port | /dev/cu.usbserial-110. The number follows the USB socket. |
| Reset | Auto-reset through DTR and RTS. No BOOT button press. |
| Upload speed | 115200. The vendor README says 921600 fails. |
| Status LED | GPIO 17, active high |
| Debug port | None |
| ADS1299 pins | MOSI 23, MISO 19, SCK 18, CS 5, PWDN 13, RESET 12, START 14, DRDY 27 |

Caution: the ADS1299 inputs are not isolated from USB. Remove all electrodes
from a person before you connect this board to a mains-powered computer.
