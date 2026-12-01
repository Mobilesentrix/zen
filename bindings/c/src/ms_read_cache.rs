//! Read cache control for engines created with the database node.
//! Contract documented in MS-FFI.md §1 ("Read cache").

use crate::engine::{ZenEngine, ZenEngineStruct};
use crate::error::ZenErrorDiscriminants;
use crate::guard::{guarded_code, guarded_ptr};
use crate::helper::safe_str_from_ptr;
use crate::ms_alloc::malloc_json;
use std::ffi::c_char;
use std::ptr::null_mut;

/// Drops the read cache's kept answers of `instance` (connection id or alias), or every kept
/// answer when `instance` is null. Writes how many were dropped to `dropped` when it is not null.
/// Returns 0 (also for an engine without the database node, which keeps nothing), or 1
/// (InvalidArgument) when `engine` is null, `instance` is not UTF-8 or names no connection.
#[no_mangle]
pub extern "C" fn zen_engine_flush_read_cache(
    engine: *const ZenEngineStruct,
    instance: *const c_char,
    dropped: *mut u64,
) -> u8 {
    guarded_code(|| {
        if engine.is_null() {
            return ZenErrorDiscriminants::InvalidArgument as u8;
        }
        let instance = if instance.is_null() {
            None
        } else {
            match safe_str_from_ptr(instance) {
                Some(name) => Some(name),
                None => return ZenErrorDiscriminants::InvalidArgument as u8,
            }
        };
        // SAFETY: a non-null `engine` was returned by a zen_engine_new_* constructor and has not
        // been freed (caller contract, as for zen_engine_evaluate).
        let zen_engine = unsafe { &*(engine as *const ZenEngine) };
        let count = match zen_engine.databases() {
            Some(databases) => match databases.flush_read_cache(instance) {
                Ok(count) => count,
                Err(_) => return ZenErrorDiscriminants::InvalidArgument as u8,
            },
            None => 0,
        };
        if !dropped.is_null() {
            // SAFETY: a non-null `dropped` points to a u64 the caller owns for this call.
            unsafe { *dropped = count as u64 };
        }
        ZenErrorDiscriminants::Zero as u8
    })
}

/// The read cache's size and counters as JSON (`entries`, `bytes`, `maxBytes`, `hits`,
/// `misses`, `bypasses`) in `malloc` memory the caller frees with `free()`; null when `engine`
/// is null or has no database node.
#[no_mangle]
pub extern "C" fn zen_engine_read_cache_stats(engine: *const ZenEngineStruct) -> *mut c_char {
    guarded_ptr(|| {
        if engine.is_null() {
            return null_mut();
        }
        // SAFETY: see zen_engine_flush_read_cache.
        let zen_engine = unsafe { &*(engine as *const ZenEngine) };
        match zen_engine.databases() {
            Some(databases) => malloc_json(&databases.read_cache_stats()).unwrap_or(null_mut()),
            None => null_mut(),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::zen_engine_free;
    use crate::loader::{ZenEngineLoaderConfig, ZenLoaderConfigKind};
    use crate::ms_alloc::take_malloc_c_string;
    use crate::ms_database::zen_engine_new_with_loader_config_and_database;
    use std::ffi::CString;
    use std::ptr::null;

    fn engine(database_config: Option<&str>) -> *mut ZenEngineStruct {
        let content = CString::new("{}").unwrap();
        let config = ZenEngineLoaderConfig {
            kind: ZenLoaderConfigKind::Static,
            content: content.as_ptr(),
            bytes: null(),
            bytes_len: 0,
        };
        match database_config {
            Some(json) => {
                let json = CString::new(json).unwrap();
                let r = zen_engine_new_with_loader_config_and_database(config, None, json.as_ptr());
                assert_eq!(r.error_code(), 0);
                r.result_ptr()
            }
            None => {
                let r = crate::engine::zen_engine_new_with_loader_config(config, None);
                assert_eq!(r.error_code(), 0);
                r.result_ptr()
            }
        }
    }

    /// A lazy connection: nothing connects until a query runs.
    const LAZY: &str = r#"{"connections":{"sr":{"url":"mysql://u:p@127.0.0.1:1/db","aliases":["starrocks"]}},
                           "readCache":{"maxBytes":1048576}}"#;

    fn stats(engine: *const ZenEngineStruct) -> Option<serde_json::Value> {
        let ptr = zen_engine_read_cache_stats(engine);
        if ptr.is_null() {
            return None;
        }
        // SAFETY: a non-null result is a malloc'd NUL-terminated string we now own.
        let text = unsafe { take_malloc_c_string(ptr) };
        Some(serde_json::from_str(text.to_str().unwrap()).unwrap())
    }

    #[test]
    fn flush_by_connection_or_all_and_stats_report_the_budget() {
        let e = engine(Some(LAZY));
        let mut dropped = 99u64;
        let alias = CString::new("starrocks").unwrap();
        assert_eq!(
            zen_engine_flush_read_cache(e, alias.as_ptr(), &mut dropped),
            0
        );
        assert_eq!(dropped, 0);
        assert_eq!(zen_engine_flush_read_cache(e, null(), null_mut()), 0);
        let unknown = CString::new("nope").unwrap();
        assert_eq!(
            zen_engine_flush_read_cache(e, unknown.as_ptr(), null_mut()),
            1
        );
        let s = stats(e).unwrap();
        assert_eq!(s["entries"], 0);
        assert_eq!(s["maxBytes"], 1_048_576);
        assert_eq!(s["hits"], 0);
        zen_engine_free(e);
    }

    #[test]
    fn engines_without_the_database_node_keep_nothing() {
        let e = engine(None);
        let mut dropped = 99u64;
        assert_eq!(zen_engine_flush_read_cache(e, null(), &mut dropped), 0);
        assert_eq!(dropped, 0);
        assert!(stats(e).is_none());
        zen_engine_free(e);
    }

    #[test]
    fn null_engine_is_an_invalid_argument() {
        assert_eq!(zen_engine_flush_read_cache(null(), null(), null_mut()), 1);
        assert!(zen_engine_read_cache_stats(null()).is_null());
    }
}
