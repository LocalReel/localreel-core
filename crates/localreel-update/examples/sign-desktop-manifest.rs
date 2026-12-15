//! Dry-run signer for synthetic desktop-update-v2 manifests.
//!
//! This example is test tooling and is not part of the shipped update path.
//! Usage: sign-desktop-manifest <manifest.json> <signature-out> <private-key-32-bytes-hex>
//! Prints `public_key=<hex>` and `key_id=<id>` is supplied by the caller's test manifest.

use std::env;
use std::fs;

use ed25519_dalek::{Signer, SigningKey};
use localreel_update::manifest::to_hex;

fn decode_key(text: &str) -> Result<[u8; 32], String> {
    let text = text.trim();
    if text.len() != 64 {
        return Err("private key must be 64 hex characters".into());
    }
    let mut key = [0u8; 32];
    for (index, byte) in key.iter_mut().enumerate() {
        let pair = &text[index * 2..index * 2 + 2];
        *byte = u8::from_str_radix(pair, 16).map_err(|_| "private key is not hex".to_string())?;
    }
    Ok(key)
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.len() != 3 {
        eprintln!("usage: sign-desktop-manifest <manifest.json> <signature-out> <private-key-hex>");
        std::process::exit(2);
    }
    let bytes = fs::read(&args[0]).unwrap_or_else(|error| {
        eprintln!("cannot read {}: {error}", args[0]);
        std::process::exit(1);
    });
    let key_bytes = decode_key(&args[2]).unwrap_or_else(|error| {
        eprintln!("{error}");
        std::process::exit(2);
    });
    let key = SigningKey::from_bytes(&key_bytes);
    let signature = key.sign(&bytes);
    fs::write(&args[1], format!("{}\n", to_hex(&signature.to_bytes()))).unwrap_or_else(|error| {
        eprintln!("cannot write {}: {error}", args[1]);
        std::process::exit(1);
    });
    println!("public_key={}", to_hex(key.verifying_key().as_bytes()));
    println!("signature={}", args[1]);
}
