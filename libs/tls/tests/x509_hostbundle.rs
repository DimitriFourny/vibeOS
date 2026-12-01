//! The host's CA bundle through this parser (what `xtask` builds the image's root store
//! from). Ignored: it reads a file outside the repository.
//!
//! ```sh
//! cargo test -p vibe-tls --release --test x509_hostbundle -- --ignored --nocapture
//! ```

use std::collections::BTreeMap;

use vibe_tls::{pem, roots};

#[test]
#[ignore]
fn host_bundle_parse_rate() {
    let path = std::env::var("CA_BUNDLE").unwrap_or_else(|_| "/etc/ssl/cert.pem".into());
    let Ok(text) = std::fs::read(&path) else {
        eprintln!("SKIPPED: no {path}");
        return;
    };
    let certs = pem::certificates(&text);
    let (file, skipped) = roots::build_file(&certs);
    let mut why: BTreeMap<String, usize> = BTreeMap::new();
    for (_, e) in &skipped {
        *why.entry(format!("{e:?}")).or_default() += 1;
    }
    let store = roots::RootStore::from_vec(file.clone()).unwrap();
    eprintln!(
        "{path}: {} certificates, {} kept ({} bytes), skipped: {why:?}",
        certs.len(),
        store.len(),
        file.len()
    );
    assert!(
        store.len() * 10 >= certs.len() * 9,
        "too many roots refused"
    );
}
