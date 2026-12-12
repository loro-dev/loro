#![allow(unexpected_cfgs)]
use fuzz::{fuzz_case, kv_minify_simple, test_mem_kv_fuzzer, KVAction, KVAction::*};

fn add(key: &[u8], value: &[u8]) -> KVAction {
    Add {
        key: key.to_vec(),
        value: value.to_vec(),
    }
}

fn scan(start: usize, end: usize, start_include: bool, end_include: bool) -> KVAction {
    Scan {
        start,
        end,
        start_include,
        end_include,
    }
}

#[ctor::ctor]
fn init() {
    dev_utils::setup_test_log();
}

fuzz_case!(kv add_same_key_twice; add(&[], &[254]), Flush, add(&[], &[]));

fuzz_case!(kv add_and_remove; add(&[], &[238]), Remove(0));

fuzz_case!(kv add_flush_remove; add(&[], &[]), Flush, Remove(3791655167));

fuzz_case!(kv export_and_import; add(&[], &[]), ExportAndImport);

fuzz_case!(kv add_flush_add_scan;
    add(&[], &[]),
    Flush,
    add(&[128], &[252, 169]),
    scan(12249507989402000797, 18231419743747221929, true, true),
);

fuzz_case!(kv add_some;
    add(&[255, 255, 255, 255, 63], &[]),
    add(&[255, 3], &[255]),
    add(&[255], &[]),
    add(&[], &[]),
    Flush,
    scan(18446744073709551615, 18446744073709551615, true, true),
);

fuzz_case!(kv merge_import;
    add(&[205, 197, 255, 12], &[0, 0, 9]),
    add(&[], &[]),
    Flush,
    add(&[57], &[209, 3, 255, 174, 0, 255]),
    add(&[41], &[209, 0, 41, 63, 205]),
    add(&[0, 0], &[1]),
    ExportAndImport,
    Flush,
    ExportAndImport,
    Remove(14829789716734785489),
    Remove(13191005920967349589),
    ExportAndImport,
    ExportAndImport,
    Get(13238251090391746632),
    add(&[], &[]),
);

fuzz_case!(kv scan_empty;
    add(&[0, 255], &[]),
    add(&[], &[]),
    scan(129, 0, false, false),
);

#[test]
fn minify() {
    kv_minify_simple(test_mem_kv_fuzzer, vec![])
}
