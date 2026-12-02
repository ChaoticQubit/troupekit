/// Runs the UniFFI binding generator that ships with the pinned `uniffi`
/// on the `uniffi-bindgen` command line, for example `generate --library`,
/// and writes the Swift or Kotlin sources. Built only with feature
/// `bindgen`.
fn main() {
    uniffi::uniffi_bindgen_main()
}
