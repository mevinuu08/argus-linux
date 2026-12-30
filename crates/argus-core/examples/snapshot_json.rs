//! Prints samples as JSON lines, to hold them against what the system's own
//! tools say (`packaging/linux/compare-numbers.py`).
//! `cargo run -p argus-core --example snapshot_json -- [samples] [interval ms]`

use std::time::{Duration, Instant};

use argus_core::{Collector, MetaStore};

fn main() {
    let number = |at: usize, or: u64| {
        std::env::args()
            .nth(at)
            .map_or(or, |text| text.parse().expect("a number"))
    };
    let (samples, interval) = (number(1, 2), Duration::from_millis(number(2, 1000)));
    let mut collector = Collector::new(MetaStore::new());
    for _ in 0..samples {
        std::thread::sleep(interval);
        let start = Instant::now();
        let snapshot = collector.sample();
        eprintln!("sample: {:?}", start.elapsed());
        println!(
            "{}",
            serde_json::to_string(&snapshot).expect("a sample is JSON")
        );
    }
}
