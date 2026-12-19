//! A command configured by `Client::configure` keeps the jobserver: spawned
//! again and again, even after the client is dropped and other files are
//! opened, its children still get the jobserver, never an unrelated file
//! under its fd numbers.

#[cfg(unix)]
fn main() {
    use std::{env, fs::File, os::unix::io::AsRawFd, process::Command};

    use jobslot::{CommandExt, JobserverConfig};

    /// The jobserver fds named in `flags`.
    fn named_fds(flags: &str) -> (libc::c_int, libc::c_int) {
        let fds = flags
            .split_whitespace()
            .find_map(|arg| arg.strip_prefix("--jobserver-auth="))
            .unwrap();
        let (read, write) = fds.split_once(',').unwrap();
        (read.parse().unwrap(), write.parse().unwrap())
    }

    if env::var_os("JOBSLOT_TEST_CHILD").is_some() {
        let (read, write) = named_fds(&env::var("CARGO_MAKEFLAGS").unwrap());
        let mut byte = 0u8;
        let n = unsafe { libc::read(read, (&mut byte as *mut u8).cast(), 1) };
        match (n, byte) {
            (1, b'|') => {
                assert_eq!(unsafe { libc::write(write, b"|".as_ptr().cast(), 1) }, 1);
                println!("token");
            }
            (1, _) => println!("leaked"),
            _ => println!("closed"),
        }
        return;
    }

    fn output(cmd: &mut Command) -> String {
        let output = cmd.output().unwrap();
        assert!(output.status.success(), "{:?}", output);
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    let dir = tempfile::tempdir().unwrap();
    let canary = dir.path().join("canary");
    std::fs::write(&canary, b"canary").unwrap();

    // A pipe this client created, and a fifo passed as fds: both need the
    // command to keep the client's fds open.
    let clients = [
        (jobslot::Client::new(1).unwrap(), JobserverConfig::new()),
        (
            jobslot::Client::new_with_fifo(1).unwrap(),
            JobserverConfig::new().fifo_as_fds(true),
        ),
    ];
    for (client, config) in clients {
        let mut cmd = Command::new(env::current_exe().unwrap());
        cmd.env("JOBSLOT_TEST_CHILD", "1")
            .configure_jobserver(&client, &config);
        assert_eq!(output(&mut cmd), "token");

        drop(client);
        let files = [File::open(&canary).unwrap(), File::open(&canary).unwrap()];
        let flags = cmd
            .get_envs()
            .find(|(name, _)| *name == "CARGO_MAKEFLAGS")
            .unwrap()
            .1
            .unwrap();
        let (read, write) = named_fds(flags.to_str().unwrap());
        for file in &files {
            let fd = file.as_raw_fd();
            assert!(
                fd != read && fd != write,
                "a file took a jobserver fd number"
            );
        }
        for _ in 0..2 {
            assert_eq!(output(&mut cmd), "token");
        }
    }
}

#[cfg(not(unix))]
fn main() {}
