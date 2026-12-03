//! A job skips the wait for a slot only when the fallback will run it here
//! anyway.
//!
//! With `fallback_local` the job runs on this machine whatever the queue does,
//! so a config with no remote host must start it at once. Jellyfin holds the
//! request for the first HLS segment during the wait, and hls.js abandons it
//! after 20 s, which the viewer sees as a failed transcode. With the fallback
//! forbidden the wait stays even with no remote host: it is the queue for
//! this machine's own slot, and the refusal comes after it.

use rrffmpeg::config::Host;
use rrffmpeg::locks::LockDir;
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

fn dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rrffmpeg-noremote-{}-{tag}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("temp dir");
    dir
}

fn executable(path: &Path, body: &str) {
    fs::write(path, body).expect("write script");
    let mut perm = fs::metadata(path).expect("stat script").permissions();
    perm.set_mode(0o755);
    fs::set_permissions(path, perm).expect("chmod script");
}

fn host(name: &str, local: bool) -> Host {
    Host {
        name: name.into(),
        concurrency: 1,
        light_concurrency: 2,
        capabilities: Vec::new(),
        local,
        ffmpeg_bin: None,
        ffprobe_bin: None,
        agent_addr: None,
        ssh_args: Vec::new(),
        env: BTreeMap::new(),
        paths: Vec::new(),
        reads: vec!["/m".into()],
        prefer: 0,
    }
}

fn run(config: &Path, bin: &Path, args: &[&str]) -> (Output, Duration) {
    let started = Instant::now();
    let out = Command::new(env!("CARGO_BIN_EXE_rrffmpeg"))
        .args(args)
        .env("RRFFMPEG_CONFIG", config)
        .env("RRFFMPEG_BIN", bin)
        .env_remove("RRFFMPEG_PROGRAM")
        .stdin(Stdio::null())
        .output()
        .expect("rrffmpeg starts");
    (out, started.elapsed())
}

/// A config whose only host is this machine, with the heavy slot held by
/// another process, must not wait `queue_wait_secs` before running locally.
#[test]
fn a_single_local_host_does_not_wait() {
    let root = dir("local");
    let state = root.join("state");
    fs::create_dir_all(&state).expect("state dir");

    let locks = LockDir::new(&state);
    let _hold = locks
        .try_acquire(&host("here", true), "holder", rrffmpeg::Class::Heavy)
        .expect("the only heavy slot is free");

    let marker = root.join("ran");
    let bin = root.join("local");
    executable(
        &bin,
        &format!("#!/bin/sh\ntouch '{}'\nexit 0\n", marker.display()),
    );

    let config = root.join("config.toml");
    fs::write(
        &config,
        format!(
            "state_dir = \"{state}\"\nqueue_wait_secs = 60\nfallback_local = true\nssh_persist_secs = 0\n\n\
             [[hosts]]\nname = \"here\"\nlocal = true\nreads = [\"/m\"]\nlight_concurrency = 2\n",
            state = state.display()
        ),
    )
    .expect("config");

    let (out, elapsed) = run(&config, &bin, &["-i", "file:/m/x.mkv", "-c:v", "libx264"]);

    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(marker.exists(), "the local binary did not run");
    assert!(
        elapsed < Duration::from_secs(10),
        "waited {elapsed:?} with nothing to wait for"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("no other host can take this job"),
        "{stderr}"
    );

    let _ = fs::remove_dir_all(&root);
}

/// With the fallback forbidden the wait stays even with no other host: it is
/// the queue for this machine's own slot, so the cap still holds, and a job
/// that cannot start within `queue_wait_secs` is refused after the wait and
/// names it (ADR 0019).
#[test]
fn a_forbidden_fallback_keeps_the_wait() {
    let root = dir("refused");
    let state = root.join("state");
    fs::create_dir_all(&state).expect("state dir");

    let locks = LockDir::new(&state);
    let _hold = locks
        .try_acquire(&host("here", true), "holder", rrffmpeg::Class::Heavy)
        .expect("the only heavy slot is free");

    let marker = root.join("ran");
    let bin = root.join("local");
    executable(
        &bin,
        &format!("#!/bin/sh\ntouch '{}'\nexit 0\n", marker.display()),
    );

    let config = root.join("config.toml");
    fs::write(
        &config,
        format!(
            "state_dir = \"{state}\"\nqueue_wait_secs = 2\nfallback_local = false\nssh_persist_secs = 0\n\n\
             [[hosts]]\nname = \"here\"\nlocal = true\nreads = [\"/m\"]\nlight_concurrency = 2\n",
            state = state.display()
        ),
    )
    .expect("config");

    let (out, elapsed) = run(&config, &bin, &["-i", "file:/m/x.mkv", "-c:v", "libx264"]);

    assert_eq!(
        out.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!marker.exists(), "a forbidden fallback still ran locally");
    assert!(
        elapsed >= Duration::from_secs(2),
        "gave up after {elapsed:?} while this machine's own slot could free"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("no worker slot after 2s"), "{stderr}");
    assert!(stderr.contains("fallback_local is false"), "{stderr}");

    let _ = fs::remove_dir_all(&root);
}

/// The wait stays when a remote worker could free a slot: that is the whole
/// point of `queue_wait_secs`, and dropping it would send jobs to the local
/// binary while the GPU host is about to be free.
#[test]
fn a_remote_candidate_keeps_the_wait() {
    let root = dir("remote");
    let state = root.join("state");
    fs::create_dir_all(&state).expect("state dir");

    let locks = LockDir::new(&state);
    let _hold = locks
        .try_acquire(&host("worker", false), "holder", rrffmpeg::Class::Heavy)
        .expect("the only heavy slot is free");

    let marker = root.join("ran");
    let bin = root.join("local");
    executable(
        &bin,
        &format!("#!/bin/sh\ntouch '{}'\nexit 0\n", marker.display()),
    );

    let config = root.join("config.toml");
    fs::write(
        &config,
        format!(
            "state_dir = \"{state}\"\nqueue_wait_secs = 2\nfallback_local = true\nssh_persist_secs = 0\n\n\
             [[hosts]]\nname = \"worker\"\nreads = [\"/m\"]\nconcurrency = 1\nlight_concurrency = 2\n",
            state = state.display()
        ),
    )
    .expect("config");

    let (out, elapsed) = run(&config, &bin, &["-i", "file:/m/x.mkv", "-c:v", "libx264"]);

    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(marker.exists(), "the local binary did not run");
    assert!(
        elapsed >= Duration::from_secs(2),
        "gave up after {elapsed:?} while a worker could free a slot"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("no worker slot after 2s"), "{stderr}");

    let _ = fs::remove_dir_all(&root);
}

/// A live down verdict is a reason to wait, not a reason to skip the wait:
/// the verdict expires in `down_ttl_secs` and the janitor retests the host
/// meanwhile, so the retry Jellyfin starts right after a dropped handshake
/// still gives the worker its chance instead of encoding here at once.
#[test]
fn a_down_verdict_keeps_the_wait() {
    let root = dir("down");
    let state = root.join("state");
    fs::create_dir_all(&state).expect("state dir");

    let locks = LockDir::new(&state);
    locks.mark_down("worker", Duration::from_secs(60));

    let marker = root.join("ran");
    let bin = root.join("local");
    executable(
        &bin,
        &format!("#!/bin/sh\ntouch '{}'\nexit 0\n", marker.display()),
    );

    let config = root.join("config.toml");
    fs::write(
        &config,
        format!(
            "state_dir = \"{state}\"\nqueue_wait_secs = 2\nfallback_local = true\nssh_persist_secs = 0\n\n\
             [[hosts]]\nname = \"worker\"\nreads = [\"/m\"]\nconcurrency = 1\nlight_concurrency = 2\n",
            state = state.display()
        ),
    )
    .expect("config");

    let (out, elapsed) = run(&config, &bin, &["-i", "file:/m/x.mkv", "-c:v", "libx264"]);

    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(marker.exists(), "the local binary did not run");
    assert!(
        elapsed >= Duration::from_secs(2),
        "skipped the wait after {elapsed:?} because the only worker carried a down verdict"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("no worker slot after 2s"), "{stderr}");

    let _ = fs::remove_dir_all(&root);
}
