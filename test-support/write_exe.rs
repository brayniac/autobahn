//! Write an executable file without leaving a write descriptor in the test
//! process (AB-1281, AB-1307).
//!
//! Include it in a test binary with:
//!
//! ```ignore
//! #[path = "../../../test-support/write_exe.rs"]
//! mod write_exe;
//! ```
//!
//! A test process runs tests on many threads. While `std::fs::write` holds
//! the file open, a child forked by another thread inherits the descriptor
//! until its own exec, and an exec of the file fails with ETXTBSY for as long
//! as it does. `write_exe` has a `sh` child write the file, so the test
//! process never opens it for writing, then sets mode 0o755.
#![allow(dead_code)]

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

/// Write `content` to `path` with mode 0o755, through a child process.
pub fn write_exe(path: &Path, content: &str) {
    use std::os::unix::fs::PermissionsExt;
    let mut child = Command::new("sh")
        .arg("-c")
        .arg("cat > \"$1\"")
        .arg("sh")
        .arg(path)
        .stdin(Stdio::piped())
        .spawn()
        .expect("spawn sh to write an executable");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(content.as_bytes())
        .expect("write the content to sh");
    let st = child.wait().unwrap();
    assert!(st.success(), "writing {}: {st}", path.display());
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}
