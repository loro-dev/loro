#![allow(deprecated)]
#![allow(unused_assignments)]
#![allow(clippy::uninlined_format_args)]
pub mod actions;
pub mod actor;
pub mod container;
pub mod crdt_fuzzer;
pub mod local_events;
mod macros;
pub mod one_doc_fuzzer;
pub mod shorthand;
mod value;
pub use actions::lca_biased_actions;
pub use crdt_fuzzer::{test_multi_sites, test_multi_sites_with_gc, Action, FuzzTarget};
mod mem_kv_fuzzer;
pub use local_events::fuzz_local_events;
pub use mem_kv_fuzzer::{
    minify_simple as kv_minify_simple, test_mem_kv_fuzzer, test_random_bytes_import,
    Action as KVAction,
};
pub use one_doc_fuzzer::{
    test_multi_sites_on_one_doc, test_multi_sites_on_one_doc_with_peer_seed,
    test_multi_sites_on_one_doc_with_peer_seed_and_targets,
};
