//! Kotlin/Swift binding generator for `stream-mobile-ffi`.
//!
//! Driven in `--library` mode against the built `libstream_mobile.so`, so the
//! FFI crate's own code is never linked here. See `scripts/build-android.sh`.

fn main() {
    uniffi::uniffi_bindgen_main()
}
