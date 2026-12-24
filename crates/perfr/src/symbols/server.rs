// Copyright (c) 2026 The perfr Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Read-only symbol distribution. This listener never starts the profiler
//! or installs any of its routes. Terminate HTTPS at the team's proxy.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Path as Params, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use subtle::ConstantTimeEq;
use tokio_util::io::ReaderStream;

use super::store::Key;

struct Store {
    root: PathBuf,
    authorization: String,
}

pub(super) fn serve(root: &Path, port: u16) -> Result<(), String> {
    let token = super::token()?.ok_or("set PERFR_SYMBOL_TOKEN before starting the server")?;
    if !root.is_dir() {
        return Err(format!(
            "{} is not a symbol store directory",
            root.display()
        ));
    }
    let store = Arc::new(Store {
        root: root.to_owned(),
        authorization: format!("Bearer {token}"),
    });
    let app = axum::Router::new()
        .route("/{directory}/{id}/{file}", get(download))
        .with_state(store);
    tokio::runtime::Runtime::new()
        .map_err(|e| e.to_string())?
        .block_on(async {
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
                .await
                .map_err(|e| e.to_string())?;
            let address = listener.local_addr().map_err(|e| e.to_string())?;
            println!("Serving symbols at http://{address}");
            axum::serve(listener, app).await.map_err(|e| e.to_string())
        })
}

async fn download(
    State(store): State<Arc<Store>>,
    headers: HeaderMap,
    Params((directory, id, file)): Params<(String, String, String)>,
) -> Result<Response, StatusCode> {
    let authorized = headers
        .get(header::AUTHORIZATION)
        .is_some_and(|value| bool::from(value.as_bytes().ct_eq(store.authorization.as_bytes())));
    if !authorized {
        return Ok((
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Bearer")],
        )
            .into_response());
    }
    let key = Key::from_request(&directory, &id, &file).ok_or(StatusCode::NOT_FOUND)?;
    let file = tokio::task::spawn_blocking(move || {
        let path = key.path(&store.root, false)?;
        std::fs::File::open(path)
    })
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
    .map_err(|_| StatusCode::NOT_FOUND)?;
    let len = file
        .metadata()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .len();
    let body = Body::from_stream(ReaderStream::with_capacity(
        tokio::fs::File::from_std(file),
        128 * 1024,
    ));
    Ok((
        [
            (header::CONTENT_TYPE, "application/octet-stream".to_owned()),
            (header::CONTENT_LENGTH, len.to_string()),
            (header::CACHE_CONTROL, "private, no-store".to_owned()),
        ],
        body,
    )
        .into_response())
}
