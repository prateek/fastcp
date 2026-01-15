use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use filetime::{set_file_times, FileTime};
use tempfile::TempDir;

fn fastcp_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_fastcp"))
}

fn run_fastcp(args: &[&str], cwd: Option<&Path>) -> Output {
    let mut cmd = Command::new(fastcp_bin());
    cmd.args(args);
    if let Some(cwd) = cwd {
        cmd.current_dir(cwd);
    }
    cmd.output().expect("failed to run fastcp")
}

fn bytes(n: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        out.push(((i * 31 + 7) % 251) as u8);
    }
    out
}

#[test]
fn copy_single_file() {
    let td = TempDir::new().unwrap();
    let src = td.path().join("src.bin");
    let dst = td.path().join("dst.bin");
    let data = bytes(256 * 1024);
    fs::write(&src, &data).unwrap();

    let out = run_fastcp(&[src.to_str().unwrap(), dst.to_str().unwrap()], None);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(fs::read(&dst).unwrap(), data);
}

#[test]
fn multiple_sources_requires_existing_dir() {
    let td = TempDir::new().unwrap();
    let src1 = td.path().join("a.txt");
    let src2 = td.path().join("b.txt");
    fs::write(&src1, b"a").unwrap();
    fs::write(&src2, b"b").unwrap();

    let dst = td.path().join("dest.txt");
    let out = run_fastcp(
        &[src1.to_str().unwrap(), src2.to_str().unwrap(), dst.to_str().unwrap()],
        None,
    );
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("destination must be an existing directory"), "{stderr}");
}

#[test]
fn multiple_sources_into_dir() {
    let td = TempDir::new().unwrap();
    let src1 = td.path().join("a.txt");
    let src2 = td.path().join("b.txt");
    fs::write(&src1, b"a").unwrap();
    fs::write(&src2, b"b").unwrap();
    let dest_dir = td.path().join("dest");
    fs::create_dir(&dest_dir).unwrap();

    let out = run_fastcp(
        &[
            src1.to_str().unwrap(),
            src2.to_str().unwrap(),
            dest_dir.to_str().unwrap(),
        ],
        None,
    );
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(fs::read(dest_dir.join("a.txt")).unwrap(), b"a");
    assert_eq!(fs::read(dest_dir.join("b.txt")).unwrap(), b"b");
}

#[test]
fn dir_requires_recursive_flag() {
    let td = TempDir::new().unwrap();
    let src_dir = td.path().join("src");
    let dst_dir = td.path().join("dst");
    fs::create_dir(&src_dir).unwrap();
    fs::write(src_dir.join("file.txt"), b"hello").unwrap();

    let out = run_fastcp(&[src_dir.to_str().unwrap(), dst_dir.to_str().unwrap()], None);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("omitting directory"), "{stderr}");
    assert!(!dst_dir.exists());
}

#[test]
fn recursive_dir_copy() {
    let td = TempDir::new().unwrap();
    let src_dir = td.path().join("src");
    let dst_dir = td.path().join("dst");
    fs::create_dir_all(src_dir.join("nested")).unwrap();
    fs::write(src_dir.join("nested").join("file.txt"), b"hello").unwrap();

    let out = run_fastcp(&["-r", src_dir.to_str().unwrap(), dst_dir.to_str().unwrap()], None);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(fs::read(dst_dir.join("nested").join("file.txt")).unwrap(), b"hello");
}

#[test]
fn symlink_is_preserved_by_default() {
    let td = TempDir::new().unwrap();
    let target = td.path().join("target.txt");
    fs::write(&target, b"hello").unwrap();

    let src_link = td.path().join("src.link");
    std::os::unix::fs::symlink("target.txt", &src_link).unwrap();

    let dst_link = td.path().join("dst.link");
    let out = run_fastcp(&[src_link.to_str().unwrap(), dst_link.to_str().unwrap()], None);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let meta = fs::symlink_metadata(&dst_link).unwrap();
    assert!(meta.file_type().is_symlink());
    assert_eq!(fs::read_link(&dst_link).unwrap(), PathBuf::from("target.txt"));
}

#[test]
fn follow_symlinks_copies_target() {
    let td = TempDir::new().unwrap();
    let target = td.path().join("target.txt");
    fs::write(&target, b"hello").unwrap();

    let src_link = td.path().join("src.link");
    std::os::unix::fs::symlink("target.txt", &src_link).unwrap();

    let dst = td.path().join("dst.txt");
    let out = run_fastcp(&["-L", src_link.to_str().unwrap(), dst.to_str().unwrap()], None);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let meta = fs::symlink_metadata(&dst).unwrap();
    assert!(!meta.file_type().is_symlink());
    assert_eq!(fs::read(&dst).unwrap(), b"hello");
}

#[test]
fn dry_run_does_not_write() {
    let td = TempDir::new().unwrap();
    let src = td.path().join("src.txt");
    let dst = td.path().join("dst.txt");
    fs::write(&src, b"hello").unwrap();

    let out = run_fastcp(&["-n", src.to_str().unwrap(), dst.to_str().unwrap()], None);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert!(!dst.exists());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("copy"), "{stdout}");
}

#[test]
fn preserve_mode_and_mtime() {
    let td = TempDir::new().unwrap();
    let src = td.path().join("src.txt");
    let dst = td.path().join("dst.txt");
    fs::write(&src, b"hello").unwrap();

    let mut perms = fs::metadata(&src).unwrap().permissions();
    perms.set_mode(0o700);
    fs::set_permissions(&src, perms).unwrap();

    let fixed = FileTime::from_unix_time(1_700_000_000, 123_000_000);
    set_file_times(&src, fixed, fixed).unwrap();

    let src_meta = fs::metadata(&src).unwrap();
    let out = run_fastcp(&["-p", src.to_str().unwrap(), dst.to_str().unwrap()], None);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));

    let dst_meta = fs::metadata(&dst).unwrap();
    assert_eq!(dst_meta.mtime(), src_meta.mtime());
    assert_eq!(dst_meta.mtime_nsec(), src_meta.mtime_nsec());
    assert_eq!(dst_meta.mode() & 0o777, src_meta.mode() & 0o777);
}

#[test]
fn destination_inside_source_errors() {
    let td = TempDir::new().unwrap();
    let src_dir = td.path().join("src");
    fs::create_dir_all(src_dir.join("nested")).unwrap();
    fs::write(src_dir.join("nested").join("file.txt"), b"hello").unwrap();

    let dst_inside = src_dir.join("nested").join("dst");
    let out = run_fastcp(&["-r", src_dir.to_str().unwrap(), dst_inside.to_str().unwrap()], None);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("destination"), "{stderr}");
}
