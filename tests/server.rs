use std::env;
use std::fs::File;
use std::io::prelude::*;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::thread;

#[cfg(any(feature = "tokio", not(unix)))]
use jobslot::AsyncAcquireClient;
use jobslot::{Client, IntoTryAcquireClientError, JobserverConfig, TryAcquireClient};

fn get_try_acquire_client(client: Client) -> TryAcquireClient {
    match client.into_try_acquire_client() {
        Ok(client) | Err(IntoTryAcquireClientError::IncompatibleWithOlderMake(client)) => client,
        Err(err) => panic!("{}", err),
    }
}

#[cfg(unix)]
#[test]
fn limit_beyond_pipe_capacity() {
    // More tokens than the pipe holds: an error, not a hang.
    let limit = 1 << 20;
    for client in [Client::new(limit), Client::new_with_fifo(limit)] {
        let err = client.unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock);
        assert!(err.to_string().contains("capacity"), "{}", err);
    }
}

fn env_of<'a>(cmd: &'a Command, name: &str) -> Option<&'a std::ffi::OsStr> {
    cmd.get_envs().find(|(key, _)| *key == name)?.1
}

#[test]
fn config_picks_the_env_vars() {
    let c = Client::new(1).unwrap();

    let mut cmd = Command::new("true");
    c.configure(&mut cmd, &JobserverConfig::new());
    assert!(env_of(&cmd, "CARGO_MAKEFLAGS").is_some());
    assert!(env_of(&cmd, "MAKEFLAGS").is_none());
    assert!(env_of(&cmd, "MFLAGS").is_none());

    let mut cmd = Command::new("true");
    c.configure(&mut cmd, &JobserverConfig::new().cargo(false));
    assert_eq!(cmd.get_envs().count(), 0);

    let mut cmd = Command::new("true");
    let config = JobserverConfig::new()
        .cargo(false)
        .make(true)
        .extra_env("MY_FLAGS");
    c.configure(&mut cmd, &config);

    // An inherited one would name another jobserver
    assert!(cmd
        .get_envs()
        .any(|(key, val)| key == "CARGO_MAKEFLAGS" && val.is_none()));
    let value = env_of(&cmd, "MAKEFLAGS").unwrap();
    assert_eq!(env_of(&cmd, "MFLAGS"), Some(value));
    assert_eq!(env_of(&cmd, "MY_FLAGS"), Some(value));
}

#[cfg(unix)]
#[test]
fn config_passes_fifo_by_path_unless_asked() {
    let c = Client::new_with_fifo(1).unwrap();

    let mut cmd = Command::new("true");
    c.configure(&mut cmd, &JobserverConfig::new());
    let value = env_of(&cmd, "CARGO_MAKEFLAGS").unwrap().to_str().unwrap();
    assert!(value.starts_with("-j --jobserver-auth=fifo:/"), "{}", value);
    assert!(!value.contains("--jobserver-fds"), "{}", value);

    let mut cmd = Command::new("true");
    c.configure(&mut cmd, &JobserverConfig::new().fifo_as_fds(true));
    let value = env_of(&cmd, "CARGO_MAKEFLAGS").unwrap().to_str().unwrap();
    assert!(!value.contains("fifo:"), "{}", value);
    assert!(value.contains("--jobserver-auth="), "{}", value);
}

#[tokio::test]
async fn server_smoke() {
    let c = Client::new(1).unwrap();
    drop(c.acquire().unwrap());
    drop(c.acquire().unwrap());

    let client = get_try_acquire_client(c);
    drop(client.try_acquire().unwrap().unwrap());
    drop(client.try_acquire().unwrap().unwrap());

    assert!(client.try_acquire_raw().unwrap());
    assert!(!client.try_acquire_raw().unwrap());
    client.release_raw().unwrap();

    #[cfg(any(feature = "tokio", not(unix)))]
    {
        let client = AsyncAcquireClient::new(client.clone()).unwrap();
        drop(client.acquire().await.unwrap());
        drop(client.acquire_owned().await.unwrap());
    }
}

#[tokio::test]
async fn server_multiple() {
    let c = Client::new(2).unwrap();
    let a = c.acquire().unwrap();
    let b = c.acquire().unwrap();
    drop((a, b));

    let client = get_try_acquire_client(c);
    let a = client.try_acquire().unwrap().unwrap();
    let b = client.try_acquire().unwrap().unwrap();
    drop((a, b));

    #[cfg(any(feature = "tokio", not(unix)))]
    {
        let client = AsyncAcquireClient::new(client.clone()).unwrap();
        let a = client.acquire().await.unwrap();
        let b = client.acquire().await.unwrap();
        drop((a, b))
    }
}

#[test]
fn server_available() {
    for c in [Client::new(10), Client::new_with_fifo(10)] {
        let c = c.unwrap();
        assert_eq!(c.available().unwrap(), 10);
        let a = c.acquire().unwrap();
        assert_eq!(c.available().unwrap(), 9);
        drop(a);
        assert_eq!(c.available().unwrap(), 10);
    }
}

#[test]
fn server_none_available() {
    let c = Client::new(2).unwrap();
    assert_eq!(c.available().unwrap(), 2);
    let a = c.acquire().unwrap();
    assert_eq!(c.available().unwrap(), 1);
    let b = c.acquire().unwrap();
    assert_eq!(c.available().unwrap(), 0);
    drop(a);
    assert_eq!(c.available().unwrap(), 1);
    drop(b);
    assert_eq!(c.available().unwrap(), 2);
}

#[test]
fn server_blocks() {
    let c = Client::new(1).unwrap();
    let a = c.acquire().unwrap();
    let hit = Arc::new(AtomicBool::new(false));
    let hit2 = hit.clone();
    let (tx, rx) = mpsc::channel();
    let t = thread::spawn(move || {
        tx.send(()).unwrap();
        let _b = c.acquire().unwrap();
        hit2.store(true, Ordering::SeqCst);
    });
    rx.recv().unwrap();
    assert!(!hit.load(Ordering::SeqCst));
    drop(a);
    t.join().unwrap();
    assert!(hit.load(Ordering::SeqCst));
}

#[test]
fn make_as_a_single_thread_client() {
    let c = Client::new(1).unwrap();
    let td = tempfile::tempdir().unwrap();

    let prog = env::var("MAKE").unwrap_or_else(|_| "make".to_string());
    let mut cmd = Command::new(prog);
    cmd.current_dir(td.path());

    File::create(td.path().join("Makefile"))
        .unwrap()
        .write_all(
            b"
all: foo bar
foo:
\techo foo
bar:
\techo bar
",
        )
        .unwrap();

    // The jobserver protocol means that the `make` process itself "runs with a
    // token", so we acquire our one token to drain the jobserver, and this
    // should mean that `make` itself never has a second token available to it.
    let _a = c.acquire();
    c.configure(&mut cmd, &JobserverConfig::new().make(true));
    let output = cmd.output().unwrap();
    println!(
        "\n\t=== stderr\n\t\t{}",
        String::from_utf8_lossy(&output.stderr).replace('\n', "\n\t\t")
    );
    println!(
        "\t=== stdout\n\t\t{}",
        String::from_utf8_lossy(&output.stdout).replace('\n', "\n\t\t")
    );

    assert!(output.status.success());
    assert!(output.stderr.is_empty());

    let stdout = String::from_utf8_lossy(&output.stdout).replace("\r\n", "\n");
    let a = "\
echo foo
foo
echo bar
bar
";
    let b = "\
echo bar
bar
echo foo
foo
";

    assert!(stdout == a || stdout == b);
}

#[test]
fn make_as_a_multi_thread_client() {
    let c = Client::new(1).unwrap();
    let td = tempfile::tempdir().unwrap();

    let prog = env::var("MAKE").unwrap_or_else(|_| "make".to_string());
    let mut cmd = Command::new(prog);
    cmd.current_dir(td.path());

    File::create(td.path().join("Makefile"))
        .unwrap()
        .write_all(
            b"
all: foo bar
foo:
\techo foo
bar:
\techo bar
",
        )
        .unwrap();

    // We're leaking one extra token to `make` sort of violating the makefile
    // jobserver protocol. It has the desired effect though.
    c.configure(&mut cmd, &JobserverConfig::new().make(true));
    let output = cmd.output().unwrap();
    println!(
        "\n\t=== stderr\n\t\t{}",
        String::from_utf8_lossy(&output.stderr).replace('\n', "\n\t\t")
    );
    println!(
        "\t=== stdout\n\t\t{}",
        String::from_utf8_lossy(&output.stdout).replace('\n', "\n\t\t")
    );

    assert!(output.status.success());
}

#[test]
fn zero_client() {
    let client = Client::new(0).unwrap();
    let (tx, rx) = mpsc::channel();

    let handle = thread::spawn({
        let client = client.clone();
        move || {
            for _ in 0..1000 {
                tx.send(client.acquire()).unwrap();
            }
        }
    });

    let client = get_try_acquire_client(client);

    for _ in 0..1000 {
        assert!(client.try_acquire().unwrap().is_none());
        assert!(rx.try_recv().is_err());
    }

    assert!(!handle.is_finished());
}
