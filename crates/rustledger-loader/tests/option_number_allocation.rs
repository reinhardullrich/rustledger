//! Guard against quadratic allocation when reading long display examples.
//! Keep this test isolated because dhat counts all threads.

#[cfg(not(miri))]
#[global_allocator]
static ALLOC: dhat::Alloc = dhat::Alloc;

use rustledger_loader::Options;

/// The most bytes setting an option may allocate per byte of its value.
const MAX_BYTES_PER_INPUT_BYTE: u64 = 20;

#[test]
#[cfg_attr(
    miri,
    ignore = "dhat's global allocator and backtraces are not useful under Miri; \
              this test checks allocation volume, not memory safety"
)]
fn test_options_set_long_number_allocation_is_linear() {
    let zeros = "0".repeat(4_000);
    // Built before profiling starts, so only `set`'s own work is counted.
    let cases = [
        ("display_precision", format!("USD:{zeros}1{zeros}x")),
        ("display_precision", format!("USD:{zeros}.1{zeros}")),
        ("display_precision", format!("EUR:0.{zeros}1")),
    ];
    let mut options: Vec<Options> = cases.iter().map(|_| Options::new()).collect();

    let _profiler = dhat::Profiler::builder().testing().build();
    for ((key, value), options) in cases.iter().zip(&mut options) {
        let before = dhat::HeapStats::get().total_bytes;
        options.set(key, value);
        let allocated = dhat::HeapStats::get().total_bytes - before;
        let len = u64::try_from(value.len()).expect("a value length fits in u64");
        assert!(
            allocated <= MAX_BYTES_PER_INPUT_BYTE * len,
            "setting {key} allocated {allocated} bytes for a {len}-byte value"
        );
    }

    assert_eq!(options[0].warnings[0].code, "E7002");
    assert_eq!(options[1].display_precision["USD"], 4001);
    assert_eq!(options[2].display_precision["EUR"], 4001);
}
