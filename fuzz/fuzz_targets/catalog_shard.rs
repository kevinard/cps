#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| cps::fuzz::catalog_shard(data));
