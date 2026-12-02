//! Entry points for the cargo-fuzz targets in `fuzz/`, compiled only with
//! `--cfg fuzzing`. Each takes arbitrary bytes, panics only when a parser
//! breaks one of its own invariants, and lives next to the parser it drives.

pub fn delta(data: &[u8]) {
    crate::repo::release::fuzz_delta(data);
}

pub fn manifest(data: &[u8]) {
    crate::kdl_format::fuzz_manifest(data);
}

pub fn gpt(data: &[u8]) {
    crate::boot::fuzz_gpt(data);
}

pub fn catalog_root(data: &[u8]) {
    crate::repo::fuzz_catalog_root(data);
}

pub fn catalog_shard(data: &[u8]) {
    crate::repo::fuzz_catalog_shard(data);
}
