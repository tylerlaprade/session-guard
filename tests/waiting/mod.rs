use std::thread;
use std::time::Duration;

const PAUSE: Duration = Duration::from_millis(20);

pub fn until<T>(
    what: &str,
    pauses_worth: Duration,
    mut look: impl FnMut() -> Result<T, String>,
) -> T {
    let mut paused = Duration::ZERO;
    loop {
        match look() {
            Ok(found) => return found,
            Err(seen) => assert!(
                paused < pauses_worth,
                "timed out waiting for {what}: {seen}"
            ),
        }
        thread::sleep(PAUSE);
        paused += PAUSE;
    }
}
