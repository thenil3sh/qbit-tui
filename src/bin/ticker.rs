//! Minimal Tokio `interval` tick-behavior scratch binary.

use tokio::time::{self, Duration};

#[tokio::main]
async fn main() {
    async fn task_that_takes_a_second() {
        println!("hello");
        time::sleep(Duration::from_secs(5)).await;
    }

    let mut interval = time::interval(Duration::from_secs(1));
    for _ in 0..5 {
        interval.tick().await;
        task_that_takes_a_second().await;
    }
}
