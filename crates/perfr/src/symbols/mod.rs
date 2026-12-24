// Copyright (c) 2026 The perfr Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Team symbol stores. Only explicit fetches and the background function
//! indexer can go to the network. The sampling path stays local.

mod client;
mod server;
mod store;

use std::path::{Path, PathBuf};

use clap::{Arg, ArgMatches, Command};

pub(crate) use client::{Client, Stats};
use store::Key;

pub fn command() -> Command {
    let store = || {
        Arg::new("store")
            .long("store")
            .value_name("DIR")
            .required(true)
            .value_parser(clap::value_parser!(PathBuf))
            .help("Root of the symbol store")
    };
    let files = || {
        Arg::new("files")
            .value_name("FILE")
            .num_args(1..)
            .required(true)
            .value_parser(clap::value_parser!(PathBuf))
    };
    Command::new("symbols")
        .about("Publish, serve or fetch ELF debug files and Windows PDBs")
        .subcommand_required(true)
        .arg_required_else_help(true)
        .after_help("Examples\n  perfr symbols add --store ./symbols app.debug engine.pdb\n  perfr symbols serve --store ./symbols\n  perfr symbols fetch ./app engine.dll\n\nSet PERFR_SYMBOL_TOKEN on the server and client. Set PERFR_SYMBOL_SERVER on the client to enable downloads.")
        .subcommand(Command::new("add")
            .about("Copy debug files into the store by build ID or PDB GUID and age")
            .arg(store()).arg(files()))
        .subcommand(Command::new("serve")
            .about("Serve the store read-only on 127.0.0.1 using PERFR_SYMBOL_TOKEN")
            .arg(store())
            .arg(Arg::new("port").long("port").default_value("44768")
                .value_parser(clap::value_parser!(u16)).help("HTTP port on loopback")))
        .subcommand(Command::new("fetch")
            .about("Cache symbols for executables or libraries from PERFR_SYMBOL_SERVER")
            .after_help("Set PERFR_SYMBOL_CACHE to override the per-user cache directory. HTTPS is required outside loopback.")
            .arg(files()))
}

pub fn run(args: &ArgMatches) -> i32 {
    match execute(args) {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("perfr symbols: {error}");
            2
        }
    }
}

fn execute(args: &ArgMatches) -> Result<(), String> {
    let (action, sub) = args.subcommand().expect("required by clap");
    let root = || sub.get_one::<PathBuf>("store").unwrap();
    if action == "serve" {
        return server::serve(root(), *sub.get_one::<u16>("port").unwrap());
    }
    let client = if action == "fetch" {
        Some(Client::from_env()?.ok_or("set PERFR_SYMBOL_SERVER to the symbol store URL")?)
    } else {
        None
    };
    for path in sub.get_many::<PathBuf>("files").unwrap() {
        let result = match &client {
            Some(client) => Key::module(path).and_then(|key| client.fetch(&key)),
            None => store::add(root(), path),
        };
        let dest = result.map_err(|error| format!("{}: {error}", path.display()))?;
        println!("{}", dest.display());
    }
    Ok(())
}

fn token() -> Result<Option<String>, String> {
    match std::env::var("PERFR_SYMBOL_TOKEN") {
        Err(std::env::VarError::NotPresent) => Ok(None),
        Ok(value)
            if (1..=1024).contains(&value.len()) && value.bytes().all(|b| b.is_ascii_graphic()) =>
        {
            Ok(Some(value))
        }
        _ => Err(
            "PERFR_SYMBOL_TOKEN must contain 1 to 1024 printable ASCII characters without spaces"
                .into(),
        ),
    }
}

fn cache_root() -> Option<PathBuf> {
    let dir = |key| {
        std::env::var_os(key)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    if let Some(root) = dir("PERFR_SYMBOL_CACHE") {
        return Some(root);
    }
    let cache = if cfg!(windows) {
        dir("LOCALAPPDATA")
    } else {
        dir("XDG_CACHE_HOME").or_else(|| dir("HOME").map(|home| home.join(".cache")))
    };
    cache.map(|dir| dir.join("perfr").join("symbols"))
}

/// The local search order is identical for disassembly and function names.
pub fn elf_debug_file(
    path: &str,
    metadata: &perfr_object::ElfMetadata,
    client: Option<&Client>,
) -> Option<PathBuf> {
    if let Some(local) = perfr_object::detached_debug_file(Path::new(path), metadata) {
        return Some(local);
    }
    // A full DWARF build already has its own line table and symbol names.
    if metadata.has_debug_info && metadata.has_symtab {
        return None;
    }
    lookup(&Key::elf(&metadata.build_id)?, path, client)
}

#[cfg(any(test, target_os = "linux", target_os = "windows"))]
pub fn pdb_file(
    path: &str,
    info: &perfr_object::PdbDebugInfo,
    client: Option<&Client>,
) -> Option<PathBuf> {
    let key = Key::pdb(info)?;
    perfr_object::symbol_store_roots()
        .iter()
        .find_map(|root| key.existing(root))
        .or_else(|| lookup(&key, path, client))
}

fn lookup(key: &Key, path: &str, client: Option<&Client>) -> Option<PathBuf> {
    if let Some(client) = client {
        return client.lookup(key, path);
    }
    key.existing(&cache_root()?)
}
