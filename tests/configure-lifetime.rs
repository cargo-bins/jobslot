//! A command configured by `Client::configure_and_run` keeps its `pre_exec`
//! hook after `configure_and_run` returns. Spawning it again, even after the
//! client is dropped and its fd numbers are reused for unrelated files, must
//! neither leak those files into the child nor fail.

#[cfg(unix)]
fn main() {
    use std::{env, fs::File, os::unix::io::AsRawFd, process::Command};

    fn read_byte(fd: libc::c_int) -> Option<u8> {
        let mut byte = 0u8;
        let n = unsafe { libc::read(fd, (&mut byte as *mut u8).cast(), 1) };
        (n == 1).then_some(byte)
    }

    if let Some(fds) = env::var_os("JOBSLOT_TEST_FDS") {
        let (read, write) = fds.to_str().unwrap().split_once(',').unwrap();
        let (read, write) = (read.parse().unwrap(), write.parse().unwrap());
        match read_byte(read) {
            Some(b'|') => {
                assert_eq!(unsafe { libc::write(write, b"|".as_ptr().cast(), 1) }, 1);
                println!("token");
            }
            Some(_) => println!("leaked"),
            None => println!("closed"),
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

    let client = jobslot::Client::new(1).unwrap();
    let mut cmd = Command::new(env::current_exe().unwrap());
    let first = client
        .configure_and_run(&mut cmd, |cmd| {
            let flags = cmd
                .get_envs()
                .find(|(name, _)| *name == "CARGO_MAKEFLAGS")
                .unwrap()
                .1
                .unwrap()
                .to_str()
                .unwrap()
                .to_owned();
            let fds = flags
                .split_whitespace()
                .find_map(|arg| arg.strip_prefix("--jobserver-auth="))
                .unwrap();
            cmd.env("JOBSLOT_TEST_FDS", fds);
            Ok(output(cmd))
        })
        .unwrap();
    assert_eq!(first, "token");

    // Spawned again with the fd numbers now naming unrelated files.
    drop(client);
    let files = [File::open(&canary).unwrap(), File::open(&canary).unwrap()];
    let fds = format!("{},{}", files[0].as_raw_fd(), files[1].as_raw_fd());
    let env = cmd.get_envs().find(|(name, _)| *name == "JOBSLOT_TEST_FDS");
    assert_eq!(env.unwrap().1.unwrap(), &*fds, "the numbers weren't reused");
    assert_eq!(output(&mut cmd), "closed");

    // Spawned again with the fd numbers closed.
    drop(files);
    assert_eq!(output(&mut cmd), "closed");
}

#[cfg(not(unix))]
fn main() {}
