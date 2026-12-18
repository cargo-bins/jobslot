//! A program that inherited a jobserver and then marked its inherited fds
//! close-on-exec still passes the jobserver to its children, but never an
//! unrelated file that took the number of a closed jobserver fd.

#[cfg(unix)]
fn main() {
    use std::{env, fs::File, mem, os::unix::io::IntoRawFd, process::Command};

    use jobslot::Client;

    fn run(client: &Client, role: &str) {
        let mut cmd = Command::new(env::current_exe().unwrap());
        cmd.env("JOBSLOT_TEST_ROLE", role);
        let status = client
            .configure_and_run(&mut cmd, |cmd| cmd.status())
            .unwrap();
        assert!(status.success(), "{} failed", role);
    }

    /// The jobserver fds named in our environment.
    fn named_fds() -> [libc::c_int; 2] {
        let flags = env::var("CARGO_MAKEFLAGS").unwrap();
        let fds = flags
            .split_once("--jobserver-auth=")
            .unwrap()
            .1
            .split(' ')
            .next()
            .unwrap();
        let (read, write) = fds.split_once(',').unwrap();
        [read.parse().unwrap(), write.parse().unwrap()]
    }

    /// Whether configuring a command for `client` adds a `pre_exec` hook,
    /// which keeps std from spawning it with `posix_spawn`.
    fn adds_hook(client: &Client) -> bool {
        struct Recorder(bool);
        impl jobslot::Command for Recorder {
            fn env<K, V>(&mut self, _: K, _: V) -> &mut Self {
                self
            }
            fn env_remove<K>(&mut self, _: K) -> &mut Self {
                self
            }
            unsafe fn pre_exec<F>(&mut self, _: F) -> &mut Self {
                self.0 = true;
                self
            }
        }
        let mut cmd = Recorder(false);
        client.configure_and_run(&mut cmd, |_| Ok(())).unwrap();
        cmd.0
    }

    fn is_open(fd: libc::c_int) -> bool {
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        flags != -1
    }

    match env::var("JOBSLOT_TEST_ROLE").as_deref() {
        // Owns the jobserver.
        Err(_) => {
            let client = Client::new(1).unwrap();
            run(&client, "middle");
            run(&client, "middle-reused");
        }
        // Inherits the jobserver, then keeps every inherited fd from leaking
        // into its children, like cargo-binstall does.
        Ok("middle") => {
            let client = unsafe { Client::from_env() }.expect("no jobserver from the server");
            assert!(
                !adds_hook(&client),
                "hook for fds that stay open across exec"
            );
            for fd in 3..1024 {
                unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
            }
            assert!(adds_hook(&client), "no hook for close-on-exec fds");
            run(&client, "leaf");
        }
        Ok("leaf") => {
            let client = unsafe { Client::from_env() }.expect("no jobserver from the middle");
            drop(client.acquire().unwrap());
        }
        // Inherits the jobserver, then closes the inherited fds and opens
        // files under their numbers.
        Ok("middle-reused") => {
            let client = unsafe { Client::from_env() }.expect("no jobserver from the server");
            let named = named_fds();
            let mut opened = Vec::new();
            for fd in named {
                unsafe { libc::close(fd) };
                let file = File::open("/dev/null").unwrap();
                opened.push(file.into_raw_fd());
            }
            opened.sort_unstable();
            let mut expected = named;
            expected.sort_unstable();
            assert_eq!(opened, expected, "the numbers weren't reused");
            for fd in opened {
                unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
            }
            assert!(!adds_hook(&client), "hook for unrelated files");
            run(&client, "leaf-reused");
            mem::drop(client);
        }
        Ok("leaf-reused") => {
            for fd in named_fds() {
                assert!(!is_open(fd), "fd {} leaked", fd);
            }
        }
        Ok(role) => panic!("unknown role {}", role),
    }
}

#[cfg(not(unix))]
fn main() {}
