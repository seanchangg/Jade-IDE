//! Tests with the real lldb on a program that does not run. macOS needs no
//! permission for this. `frame variable` needs a process, so these tests prove
//! the path through `expression`. `tests/integration.rs` has the live tests.

use super::*;

/// The data is in the file of the program: the vectors are `Raw` structs with
/// the layout of libc++, because a constructor does not run here.
const PROGRAM: &str = r#"
#include <array>
#include <cstdint>
#include <vector>
struct Matrix { uint32_t rows, cols; size_t elem_size; std::vector<char> matrix; };
struct Raw { char *begin, *end, *cap; };
struct RawMatrix { uint32_t rows, cols; size_t elem_size; Raw matrix; };
typedef float Row[4];
typedef float *FloatPointer;

float M[3][4] = {{1, 2, 3, 4}, {5, 6, 7, 8}, {9, 10, 11, 12}};
float *P = &M[1][0];
float *NONE = nullptr;
void *V = &M;
FloatPointer FP = &M[2][0];
Row R = {9, 8, 7, 6};
int ONE[1] = {42};
std::array<double, 3> ARR = {1, 2, 3};
char big[262144] = {1, 2, 3};
RawMatrix raw = {2, 3, 4, {big, big + 262144, big + 262144}};
std::vector<char> instance;
Matrix other;

int main() {
  return (int)(P[0] + (V != 0) + FP[0] + R[0] + ONE[0] + ARR[0] + raw.rows + instance.size() +
               other.rows + (NONE != 0));
}
"#;

/// Compile the program and open it in lldb. `None` without the tools.
async fn open(name: &str, spec: LaunchSpec) -> Option<(Session, std::path::PathBuf)> {
    let dir = std::env::temp_dir().join(format!("jade-debug-static-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("prog.cpp"), PROGRAM).unwrap();
    // Without `-no_fixup_chains`, the pointers in the file are not addresses.
    let compiled = std::process::Command::new("clang++")
        .args(["-O0", "-g", "-std=c++17", "-Wl,-no_fixup_chains"])
        .args(["-o", "prog", "prog.cpp"])
        .current_dir(&dir)
        .output();
    if !compiled.is_ok_and(|output| output.status.success()) {
        eprintln!("skipping: clang++ cannot compile the program");
        return None;
    }
    let (driver, _events) = LldbDriver::new();
    let spec = LaunchSpec {
        program: dir.join("prog").display().to_string(),
        cwd: dir.display().to_string(),
        ..spec
    };
    let Ok(mut session) = driver.open_session(&spec) else {
        eprintln!("skipping: lldb is not available");
        return None;
    };
    session.handshake(&spec).await.expect("the handshake");
    Some((session, dir))
}

fn floats(bytes: &[u8]) -> Vec<f32> {
    bytes
        .chunks_exact(4)
        .map(|b| f32::from_ne_bytes(b.try_into().unwrap()))
        .collect()
}

#[tokio::test]
async fn buffers_of_a_static_program() {
    let Some((mut session, dir)) = open("buffers", LaunchSpec::default()).await else {
        return;
    };
    let matrix: Vec<f32> = (1..=12).map(|n| n as f32).collect();

    let m = session.read_buffer("M", 1 << 20).await.unwrap();
    assert_eq!(m.elem_type.as_deref(), Some("float"));
    assert_eq!(m.extents, [3, 4]);
    assert_eq!(m.total_bytes, Some(48));
    assert_eq!(floats(&m.bytes), matrix);

    let row = session.read_buffer("M[1]", 8).await.unwrap();
    assert_eq!(row.address, m.address + 16);
    assert_eq!((row.extents, row.total_bytes), (vec![4], Some(16)));
    assert_eq!(floats(&row.bytes), [5.0, 6.0]);

    // `malloc_size` needs a process, so a pointer has no size here.
    for (expr, first) in [("P", 5.0), ("P + 1", 6.0), ("FP", 9.0), ("&M[0][2]", 3.0)] {
        let p = session.read_buffer(expr, 8).await.unwrap();
        assert_eq!(p.elem_type.as_deref(), Some("float"), "{expr}");
        assert_eq!((p.extents, p.total_bytes), (vec![], None), "{expr}");
        assert_eq!(floats(&p.bytes)[0], first, "{expr}");
    }
    let v = session.read_buffer("V", 48).await.unwrap();
    assert_eq!(v.elem_type, None);
    assert_eq!(floats(&v.bytes), matrix);

    let r = session.read_buffer("R", 1024).await.unwrap();
    assert_eq!((r.extents, r.total_bytes), (vec![4], Some(16)));
    assert_eq!(floats(&r.bytes), [9.0, 8.0, 7.0, 6.0]);

    let one = session.read_buffer("ONE", 1024).await.unwrap();
    assert_eq!((one.extents, one.total_bytes), (vec![1], Some(4)));
    assert_eq!(one.bytes, 42i32.to_ne_bytes());

    let array = session.read_buffer("ARR", 1024).await.unwrap();
    assert_eq!(array.elem_type.as_deref(), Some("double"));
    assert_eq!((array.extents, array.total_bytes), (vec![3], Some(24)));
    assert_eq!(array.bytes[8..16], 2f64.to_ne_bytes());

    let vector = session
        .read_buffer("((Matrix *)&raw)->matrix", 262144)
        .await
        .unwrap();
    assert_eq!(vector.elem_type.as_deref(), Some("char"));
    assert_eq!((vector.extents, vector.total_bytes), (vec![], Some(262144)));
    assert_eq!(vector.bytes.len(), 262144);
    assert_eq!(vector.bytes[..4], [1, 2, 3, 0]);

    let empty = session.read_buffer("instance", 1024).await.unwrap();
    assert_eq!((empty.bytes, empty.total_bytes), (vec![], Some(0)));

    // A read past the end of the mapped memory gives the bytes that exist.
    let short = session.read_buffer("P", 64 << 20).await.unwrap();
    assert!(short.bytes.len() > 48 && short.bytes.len() < 64 << 20);

    for (expr, text) in [
        ("other", "`other` has the type `Matrix`. Use a pointer"),
        ("other.rows", "`other.rows` has the type `uint32_t`."),
        ("NONE", "`NONE` is a null pointer."),
        ("nosuch", "use of undeclared identifier 'nosuch'"),
        ("M[", "expected expression"),
        (" \n ", "The expression is empty."),
    ] {
        let error = session.read_buffer(expr, 16).await.unwrap_err();
        assert!(error.starts_with(text), "{expr}: {error}");
    }

    // A line break does not start a second command.
    let error = session
        .read_buffer("M\nsettings set target.run-args injected", 16)
        .await;
    assert!(error.is_err());
    let args = session.command("settings show target.run-args").await.text;
    assert!(!args.contains("injected"), "{args}");

    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn lldb_gets_the_arguments_and_the_breakpoints_unchanged() {
    let text = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let args = [
        "--name",
        "node 0",
        "a\"b",
        "c\\d",
        "`1+1`",
        "$HOME",
        "it's",
        "",
        "tab\there",
        "é",
    ];
    let spec = LaunchSpec {
        args: text(&args),
        env: vec![
            ("A".to_string(), "b c".to_string()),
            ("D".to_string(), "x=\"y\" `2+2`".to_string()),
        ],
        breakpoints: vec![
            Breakpoint::new("prog.cpp", 28),
            Breakpoint::new("/no/su\"ch.cpp", 3),
            Breakpoint::new("prog.cpp", 2),
        ],
        ..LaunchSpec::default()
    };
    let Some((mut session, dir)) = open("arguments", spec).await else {
        return;
    };
    let shown = session.command("settings show target.run-args").await.text;
    for (index, arg) in args.iter().enumerate() {
        assert!(
            shown.contains(&format!("[{index}]: \"{arg}\"")),
            "{arg}: {shown}"
        );
    }
    let shown = session.command("settings show target.env-vars").await.text;
    assert!(shown.contains("  A=b c\n"), "{shown}");
    assert!(shown.contains("  D=x=\"y\" `2+2`\n"), "{shown}");

    let list = session.command("breakpoint list").await.text;
    assert_eq!(breakpoint_ids(&list, "prog.cpp", 28), [1], "{list}");
    assert_eq!(breakpoint_ids(&list, "/no/su\"ch.cpp", 3), [2], "{list}");
    assert_eq!(breakpoint_ids(&list, "prog.cpp", 2), [3], "{list}");

    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn a_launch_without_a_program_gives_the_text_of_lldb() {
    if std::process::Command::new("lldb")
        .arg("--version")
        .output()
        .is_err()
    {
        eprintln!("skipping: lldb is not available");
        return;
    }
    let (mut driver, mut events) = LldbDriver::new();
    let error = driver
        .launch(&LaunchSpec {
            program: "/no/such/program".to_string(),
            cwd: "/".to_string(),
            ..LaunchSpec::default()
        })
        .await
        .unwrap_err();
    assert!(error.to_string().contains("does not exist"), "{error}");
    assert!(events.try_recv().is_err(), "a failed launch gives no event");
}
