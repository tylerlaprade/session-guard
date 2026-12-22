//! A stand-in for a running terminal in the lockout tests: a process the
//! kernel names `alacritty`, alive until the test kills it. With `--announce`
//! it prints its process ID once it runs.

fn main() {
    if std::env::args().nth(1).as_deref() == Some("--announce") {
        println!("{}", std::process::id());
    }
    loop {
        std::thread::park();
    }
}
