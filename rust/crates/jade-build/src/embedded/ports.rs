//! Serial port scan and auto-detection (§3.4). Both drivers use it.

use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use serde_json::Value;

use super::process::run_capture;
use super::{arduino, PortChoice, PortEntry, UploadError};

const BOARD_LIST_TIMEOUT: Duration = Duration::from_secs(30);
const IOREG_TIMEOUT: Duration = Duration::from_secs(10);

/// List the serial ports. When arduino-cli exists, its `board list` gives the
/// ports, the USB ids, and the matched boards. Else the scan lists `/dev/cu.*`.
/// In both cases IOKit (`ioreg`) adds the USB product name and the ids, best
/// effort. Bluetooth and debug-console ports are not in the result. The scan
/// runs once per call. It does not poll.
pub async fn scan_ports() -> Vec<PortEntry> {
    let usb = ioreg_usb_serial().await;
    let from_cli = match arduino::find_arduino_cli() {
        Some(cli) => {
            let args: Vec<String> = ["board", "list", "--format", "json"]
                .map(String::from)
                .to_vec();
            run_capture(&cli, &args, None, &[], BOARD_LIST_TIMEOUT)
                .await
                .and_then(|c| parse_board_list_json(&c.stdout))
        }
        None => None,
    };
    let mut ports = from_cli.unwrap_or_else(list_dev_cu);
    ports.retain(|p| !is_ignored_port(&p.path));
    merge_usb_info(&mut ports, &usb);
    ports
}

/// Pick the upload port (§3.4):
/// 1. the port whose matched board equals `board`,
/// 2. else the only USB serial port,
/// 3. else none. The candidates are the USB serial ports when there are two
///    or more, else every port.
pub fn auto_detect(ports: &[PortEntry], board: &str) -> PortChoice {
    let board = board.trim();
    if !board.is_empty() {
        if let Some(p) = ports.iter().find(|p| {
            p.matched_board
                .as_deref()
                .is_some_and(|m| same_board(m, board))
        }) {
            return PortChoice::Port(p.path.clone());
        }
    }
    let usb: Vec<&PortEntry> = ports.iter().filter(|p| is_usb_serial(p)).collect();
    if usb.len() == 1 {
        return PortChoice::Port(usb[0].path.clone());
    }
    let candidates = if usb.is_empty() {
        ports.to_vec()
    } else {
        usb.into_iter().cloned().collect()
    };
    PortChoice::None { candidates }
}

/// The port to use: `configured` when it is set, else a scan and
/// [`auto_detect`]. The app calls this before the upload, so that the upload
/// and the monitor use the same port.
pub async fn resolve_port(configured: &str, board: &str) -> Result<String, UploadError> {
    let configured = configured.trim();
    if !configured.is_empty() {
        return Ok(configured.to_string());
    }
    match auto_detect(&scan_ports().await, board) {
        PortChoice::Port(p) => Ok(p),
        PortChoice::None { candidates } => Err(UploadError::NoPort { candidates }),
    }
}

/// Compare two FQBNs on `vendor:arch:board`, without the menu options.
fn same_board(a: &str, b: &str) -> bool {
    let head = |s: &str| s.split(':').take(3).collect::<Vec<_>>().join(":");
    head(a) == head(b)
}

fn is_usb_serial(p: &PortEntry) -> bool {
    if p.vid.is_some() {
        return true;
    }
    let path = p.path.to_ascii_lowercase();
    ["usbserial", "usbmodem", "slab", "wchusbserial"]
        .iter()
        .any(|s| path.contains(s))
}

fn is_ignored_port(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.contains("bluetooth") || lower.contains("debug-console")
}

/// Write a USB id as `0xXXXX`. Text that is not hex stays as it is.
fn normalize_usb_id(raw: &str) -> String {
    let t = raw.trim();
    let hex = t
        .strip_prefix("0x")
        .or_else(|| t.strip_prefix("0X"))
        .unwrap_or(t);
    match u32::from_str_radix(hex, 16) {
        Ok(n) => format!("0x{n:04X}"),
        Err(_) => t.to_string(),
    }
}

fn str_field<'a>(v: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|k| v.get(*k).and_then(Value::as_str))
        .filter(|s| !s.is_empty())
}

/// Parse `arduino-cli board list --format json`. arduino-cli 1.x writes an
/// object with a `detected_ports` array. 0.x wrote a bare array. Each item has
/// a `port` object (or the port fields at the top), and `matching_boards` (or
/// `boards`). Only serial ports are kept. `None` when the text is not JSON.
pub(crate) fn parse_board_list_json(text: &str) -> Option<Vec<PortEntry>> {
    let v: Value = serde_json::from_str(text.trim()).ok()?;
    let empty = Vec::new();
    let items = match (&v, v.get("detected_ports")) {
        (_, Some(Value::Array(a))) => a,
        (Value::Array(a), _) => a,
        // 1.x with no ports can write `{}`.
        (Value::Object(_), _) => &empty,
        _ => return None,
    };
    let mut ports = Vec::new();
    for item in items {
        let port = item.get("port").filter(|p| p.is_object()).unwrap_or(item);
        let Some(address) = str_field(port, &["address"]) else {
            continue;
        };
        let protocol = str_field(port, &["protocol"]).unwrap_or("serial");
        if protocol != "serial" {
            continue;
        }
        let boards = item
            .get("matching_boards")
            .or_else(|| item.get("boards"))
            .and_then(Value::as_array);
        let first_board = boards.and_then(|b| b.first());
        let props = port.get("properties");
        let id = |keys: &[&str]| {
            props
                .and_then(|p| str_field(p, keys))
                .or_else(|| str_field(port, keys))
                .or_else(|| first_board.and_then(|b| str_field(b, keys)))
                .map(normalize_usb_id)
        };
        let matched_board = first_board
            .and_then(|b| str_field(b, &["fqbn", "FQBN"]))
            .map(str::to_string);
        let description = first_board
            .and_then(|b| str_field(b, &["name"]))
            .or_else(|| str_field(port, &["protocol_label"]))
            .unwrap_or("")
            .to_string();
        ports.push(PortEntry {
            path: address.to_string(),
            description,
            vid: id(&["vid", "VID"]),
            pid: id(&["pid", "PID"]),
            matched_board,
        });
    }
    Some(ports)
}

/// List `/dev/cu.*`, sorted. The fallback when arduino-cli is absent.
fn list_dev_cu() -> Vec<PortEntry> {
    let mut paths: Vec<String> = std::fs::read_dir(Path::new("/dev"))
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .filter_map(|e| e.file_name().into_string().ok())
                .filter(|n| n.starts_with("cu."))
                .map(|n| format!("/dev/{n}"))
                .collect()
        })
        .unwrap_or_default();
    paths.sort();
    paths
        .into_iter()
        .map(|path| PortEntry {
            path,
            description: String::new(),
            vid: None,
            pid: None,
            matched_board: None,
        })
        .collect()
}

/// USB facts for one serial device, from IOKit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UsbInfo {
    pub vid: Option<String>,
    pub pid: Option<String>,
    pub product: Option<String>,
}

fn merge_usb_info(ports: &mut [PortEntry], usb: &HashMap<String, UsbInfo>) {
    for p in ports.iter_mut() {
        let Some(info) = usb.get(&p.path) else {
            if p.description.is_empty() {
                p.description = "Serial port".to_string();
            }
            continue;
        };
        if p.vid.is_none() {
            p.vid = info.vid.clone();
        }
        if p.pid.is_none() {
            p.pid = info.pid.clone();
        }
        if let Some(product) = &info.product {
            p.description = product.clone();
        } else if p.description.is_empty() {
            p.description = "USB serial port".to_string();
        }
    }
}

/// Run `ioreg` on the USB devices and map each serial callout path to its
/// device. Best effort: an empty map on any failure.
async fn ioreg_usb_serial() -> HashMap<String, UsbInfo> {
    let args: Vec<String> = ["-r", "-c", "IOUSBHostDevice", "-l", "-w0"]
        .map(String::from)
        .to_vec();
    match run_capture(
        Path::new("/usr/sbin/ioreg"),
        &args,
        None,
        &[],
        IOREG_TIMEOUT,
    )
    .await
    {
        Some(c) if c.code == 0 => parse_ioreg(&c.stdout),
        _ => HashMap::new(),
    }
}

/// Parse `ioreg -r -c IOUSBHostDevice -l -w0`. Each `+-o` line starts a node;
/// its column gives the depth. Each `"IOCalloutDevice"` property takes the
/// USB ids and the product name of the nearest parent node with `idVendor`.
pub(crate) fn parse_ioreg(text: &str) -> HashMap<String, UsbInfo> {
    struct Node {
        col: usize,
        name: String,
        props: HashMap<String, String>,
    }
    let mut stack: Vec<Node> = Vec::new();
    let mut map = HashMap::new();
    for line in text.lines() {
        if let Some(col) = line.find("+-o ") {
            while stack.last().is_some_and(|n| n.col >= col) {
                stack.pop();
            }
            let rest = &line[col + 4..];
            let name = rest.split("  <").next().unwrap_or(rest).trim();
            let name = name.split('@').next().unwrap_or(name).to_string();
            stack.push(Node {
                col,
                name,
                props: HashMap::new(),
            });
            continue;
        }
        let body = line.trim_start_matches([' ', '|']);
        let Some(rest) = body.strip_prefix('"') else {
            continue;
        };
        let Some((key, value)) = rest.split_once("\" = ") else {
            continue;
        };
        let value = value.trim().trim_matches('"').to_string();
        if key == "IOCalloutDevice" {
            if let Some(dev) = stack
                .iter()
                .rev()
                .find(|n| n.props.contains_key("idVendor"))
            {
                let id = |k: &str| {
                    dev.props
                        .get(k)
                        .and_then(|v| ioreg_number(v))
                        .map(|n| format!("0x{n:04X}"))
                };
                let product = ["USB Product Name", "kUSBProductString"]
                    .iter()
                    .find_map(|k| dev.props.get(*k).cloned())
                    .or_else(|| Some(dev.name.clone()))
                    .filter(|s| !s.is_empty());
                map.insert(
                    value,
                    UsbInfo {
                        vid: id("idVendor"),
                        pid: id("idProduct"),
                        product,
                    },
                );
            }
            continue;
        }
        if let Some(node) = stack.last_mut() {
            node.props.insert(key.to_string(), value);
        }
    }
    map
}

fn ioreg_number(v: &str) -> Option<u32> {
    let v = v.trim();
    match v.strip_prefix("0x") {
        Some(hex) => u32::from_str_radix(hex, 16).ok(),
        None => v.parse().ok(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn port(path: &str, vid: Option<&str>, board: Option<&str>) -> PortEntry {
        PortEntry {
            path: path.to_string(),
            description: String::new(),
            vid: vid.map(str::to_string),
            pid: None,
            matched_board: board.map(str::to_string),
        }
    }

    #[test]
    fn auto_detect_prefers_matched_board() {
        let ports = vec![
            port(
                "/dev/cu.usbmodem1101",
                Some("0x2341"),
                Some("arduino:avr:uno"),
            ),
            port(
                "/dev/cu.usbserial-110",
                Some("0x1A86"),
                Some("esp32:esp32:esp32da"),
            ),
        ];
        assert_eq!(
            auto_detect(&ports, "esp32:esp32:esp32da"),
            PortChoice::Port("/dev/cu.usbserial-110".into())
        );
        // Menu options in the setting do not stop the match.
        assert_eq!(
            auto_detect(&ports, "arduino:avr:uno:cpu=atmega328"),
            PortChoice::Port("/dev/cu.usbmodem1101".into())
        );
    }

    #[test]
    fn auto_detect_takes_the_only_usb_port() {
        let ports = vec![
            port("/dev/cu.BoseQC45", None, None),
            port("/dev/cu.usbserial-110", None, None),
        ];
        assert_eq!(
            auto_detect(&ports, "esp32:esp32:esp32da"),
            PortChoice::Port("/dev/cu.usbserial-110".into())
        );
        let by_vid = vec![
            port("/dev/cu.BoseQC45", None, None),
            port("/dev/cu.whatever", Some("0x10C4"), None),
        ];
        assert_eq!(
            auto_detect(&by_vid, ""),
            PortChoice::Port("/dev/cu.whatever".into())
        );
        let slab = vec![port("/dev/cu.SLAB_USBtoUART", None, None)];
        assert_eq!(
            auto_detect(&slab, ""),
            PortChoice::Port("/dev/cu.SLAB_USBtoUART".into())
        );
    }

    #[test]
    fn auto_detect_gives_candidates_when_unsure() {
        let two = vec![
            port("/dev/cu.BoseQC45", None, None),
            port("/dev/cu.usbserial-110", None, None),
            port("/dev/cu.usbmodem1101", None, None),
        ];
        match auto_detect(&two, "esp32:esp32:esp32da") {
            PortChoice::None { candidates } => {
                let paths: Vec<_> = candidates.iter().map(|p| p.path.as_str()).collect();
                assert_eq!(paths, ["/dev/cu.usbserial-110", "/dev/cu.usbmodem1101"]);
            }
            other => panic!("unexpected {other:?}"),
        }
        let none = vec![port("/dev/cu.BoseQC45", None, None)];
        assert_eq!(
            auto_detect(&none, ""),
            PortChoice::None {
                candidates: none.clone()
            }
        );
        assert_eq!(
            auto_detect(&[], ""),
            PortChoice::None { candidates: vec![] }
        );
    }

    // arduino-cli 1.x, with the ESP-EEG test board (CH340) on USB.
    const LIST_V1: &str = r#"{
      "detected_ports": [
        { "port": { "address": "/dev/cu.Bluetooth-Incoming-Port", "label": "/dev/cu.Bluetooth-Incoming-Port",
                    "protocol": "serial", "protocol_label": "Serial Port", "properties": {} } },
        { "port": { "address": "/dev/cu.usbserial-110", "label": "/dev/cu.usbserial-110",
                    "protocol": "serial", "protocol_label": "Serial Port (USB)",
                    "properties": { "pid": "0x7523", "serialNumber": "", "vid": "0x1A86" },
                    "hardware_id": "" } },
        { "matching_boards": [ { "name": "Arduino Uno", "fqbn": "arduino:avr:uno" } ],
          "port": { "address": "/dev/cu.usbmodem1101", "label": "/dev/cu.usbmodem1101",
                    "protocol": "serial", "protocol_label": "Serial Port (USB)",
                    "properties": { "pid": "0x0043", "vid": "0x2341" } } },
        { "port": { "address": "192.168.1.20", "label": "esp32 at 192.168.1.20",
                    "protocol": "network", "protocol_label": "Network Port", "properties": {} } }
      ]
    }"#;

    // arduino-cli 0.x: a bare array, `boards` with upper-case keys.
    const LIST_V0: &str = r#"[
      { "address": "/dev/cu.usbmodem14101", "protocol": "serial", "protocol_label": "Serial Port (USB)",
        "boards": [ { "name": "Arduino Uno", "FQBN": "arduino:avr:uno", "VID": "0x2341", "PID": "0x0043" } ] },
      { "port": { "address": "/dev/cu.usbserial-110", "protocol": "serial",
                  "protocol_label": "Serial Port (USB)", "properties": { "vid": "1a86", "pid": "7523" } } }
    ]"#;

    #[test]
    fn board_list_v1() {
        let ports = parse_board_list_json(LIST_V1).unwrap();
        assert_eq!(ports.len(), 3, "network port dropped");
        let ch340 = &ports[1];
        assert_eq!(ch340.path, "/dev/cu.usbserial-110");
        assert_eq!(ch340.vid.as_deref(), Some("0x1A86"));
        assert_eq!(ch340.pid.as_deref(), Some("0x7523"));
        assert_eq!(ch340.matched_board, None);
        assert_eq!(ch340.description, "Serial Port (USB)");
        let uno = &ports[2];
        assert_eq!(uno.matched_board.as_deref(), Some("arduino:avr:uno"));
        assert_eq!(uno.description, "Arduino Uno");
        assert_eq!(ports[0].vid, None);
    }

    #[test]
    fn board_list_v0() {
        let ports = parse_board_list_json(LIST_V0).unwrap();
        assert_eq!(ports.len(), 2);
        assert_eq!(ports[0].path, "/dev/cu.usbmodem14101");
        assert_eq!(ports[0].matched_board.as_deref(), Some("arduino:avr:uno"));
        assert_eq!(ports[0].vid.as_deref(), Some("0x2341"));
        assert_eq!(ports[1].vid.as_deref(), Some("0x1A86"));
        assert_eq!(ports[1].pid.as_deref(), Some("0x7523"));
    }

    #[test]
    fn board_list_empty_and_bad() {
        assert_eq!(parse_board_list_json("{}"), Some(vec![]));
        assert_eq!(
            parse_board_list_json(r#"{"detected_ports": []}"#),
            Some(vec![])
        );
        assert_eq!(parse_board_list_json("Error: no"), None);
    }

    #[test]
    fn ignored_ports() {
        assert!(is_ignored_port("/dev/cu.Bluetooth-Incoming-Port"));
        assert!(is_ignored_port("/dev/cu.debug-console"));
        assert!(!is_ignored_port("/dev/cu.usbserial-110"));
    }

    const IOREG: &str = r#"+-o USB Serial@01100000  <class IOUSBHostDevice, id 0x100000abc, registered, matched, active, busy 0 (5 ms), retain 30>
  | {
  |   "USB Product Name" = "USB Serial"
  |   "idProduct" = 29987
  |   "idVendor" = 6790
  |   "locationID" = 17825792
  | }
  |
  +-o AppleUSBHostLegacyClient  <class AppleUSBHostLegacyClient, id 0x100000abd>
  +-o IOUSBHostInterface@0  <class IOUSBHostInterface, id 0x100000abe>
    | {
    |   "bInterfaceNumber" = 0
    | }
    |
    +-o AppleUSBCHCOM  <class AppleUSBCHCOM, id 0x100000abf>
      +-o IOSerialBSDClient  <class IOSerialBSDClient, id 0x100000ac0>
          {
            "IOTTYBaseName" = "usbserial-"
            "IOCalloutDevice" = "/dev/cu.usbserial-110"
            "IODialinDevice" = "/dev/tty.usbserial-110"
          }

+-o Keyboard Hub@00100000  <class IOUSBHostDevice, id 0x100000b00>
  | {
  |   "idProduct" = 4096
  |   "idVendor" = 1452
  | }
"#;

    #[test]
    fn ioreg_maps_callout_to_device() {
        let map = parse_ioreg(IOREG);
        assert_eq!(map.len(), 1);
        let info = &map["/dev/cu.usbserial-110"];
        assert_eq!(info.vid.as_deref(), Some("0x1A86"));
        assert_eq!(info.pid.as_deref(), Some("0x7523"));
        assert_eq!(info.product.as_deref(), Some("USB Serial"));
    }

    #[test]
    fn merge_fills_description_and_ids() {
        let mut ports = vec![
            port("/dev/cu.usbserial-110", None, None),
            port("/dev/cu.BoseQC45", None, None),
        ];
        merge_usb_info(&mut ports, &parse_ioreg(IOREG));
        assert_eq!(ports[0].description, "USB Serial");
        assert_eq!(ports[0].vid.as_deref(), Some("0x1A86"));
        assert_eq!(ports[1].description, "Serial port");
    }
}
