mod index;
mod java;

use index::{Index, Snapshot};
use lsp_server::{Connection, Message, Notification, Request, Response};
use lsp_types::{GotoDefinitionParams, InitializeParams, Location, Range, Url};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use tree_sitter::Parser;

const MAX_OVERLAYS: usize = 64;

fn decode<T: DeserializeOwned>(params: Value) -> Option<T> {
    serde_json::from_value(params).ok()
}

fn normalized_uri(uri: &Url) -> Option<PathBuf> {
    let path = uri.to_file_path().ok()?;
    Some(path.canonicalize().unwrap_or(path))
}

fn loc(path: &Path, range: Range) -> Option<Location> {
    Some(Location::new(Url::from_file_path(path).ok()?, range))
}

fn locations(
    index: &Index,
    snapshot: &Snapshot,
    source_path: &Path,
    local: &[java::Type],
    context: &java::Header,
    name: &str,
    method: Option<(&str, usize, bool)>,
) -> Option<Location> {
    let mut names = Vec::new();
    if name.contains('.') {
        names.push(name.to_owned());
    } else {
        names.push(java::qualify(&context.package, name));
        names.extend(
            context
                .imports
                .iter()
                .filter(|import| import.rsplit('.').next() == Some(name))
                .cloned(),
        );
    }
    names.sort_unstable();
    names.dedup();
    let mut possibilities = Vec::new();
    for name in names {
        for ty in local.iter().filter(|ty| ty.qualified == name) {
            possibilities.push((source_path.to_owned(), ty));
        }
        if !snapshot.ready || index.pending() {
            if possibilities.is_empty() {
                return None;
            }
            continue;
        }
        if let Some(paths) = snapshot.names.get(&name) {
            for relative in paths {
                let path = index.root.join(relative);
                if path == source_path {
                    continue;
                }
                // Don't return a partial candidate set when another matching declaration is stale.
                if index.pending() {
                    return None;
                }
                for ty in snapshot
                    .types(&index.root, relative)?
                    .iter()
                    .filter(|ty| ty.qualified == name)
                {
                    possibilities.push((path.clone(), ty));
                }
            }
        }
        if possibilities.len() > 1 {
            return None;
        }
    }
    let (path, ty) = possibilities.pop()?;
    let range = if let Some((method, arity, static_access)) = method {
        if ty.has_parents {
            return None;
        }
        let mut matches = ty.methods.iter().filter(|candidate| {
            candidate.name == method && candidate.arity.is_none_or(|count| count == arity)
        });
        let first = matches.next()?;
        if first.arity.is_none() || (static_access && !first.is_static) || matches.next().is_some()
        {
            return None;
        }
        first.range
    } else {
        ty.range
    };
    loc(&path, range)
}

fn definition(
    indices: &[Index],
    overlays: &HashMap<PathBuf, String>,
    parser: &mut Parser,
    request: Request,
) -> Response {
    let id = request.id;
    let answer = (|| {
        let params: GotoDefinitionParams = decode(request.params)?;
        let position = params.text_document_position_params.position;
        let path = normalized_uri(&params.text_document_position_params.text_document.uri)?;
        let index = indices
            .iter()
            .filter(|index| path.starts_with(&index.root))
            .max_by_key(|index| index.root.components().count())?;
        let disk;
        let source = if let Some(overlay) = overlays.get(&path) {
            overlay.as_str()
        } else {
            disk = index::read_source(&path)?;
            &disk
        };
        let tree = java::parse(parser, source)?;
        let root = tree.root_node();
        let context = java::header(source, root);
        let lookup = java::lookup(source, root, &context, position)?;
        if let java::Lookup::Local(range) = lookup {
            return loc(&path, range);
        }
        let local = java::types(source, root, &context);
        let snapshot = index.view.read().ok()?.clone();
        match lookup {
            java::Lookup::Type(name) => {
                locations(index, &snapshot, &path, &local, &context, &name, None)
            }
            java::Lookup::Method(ty, method, arity, static_access) => locations(
                index,
                &snapshot,
                &path,
                &local,
                &context,
                &ty,
                Some((&method, arity, static_access)),
            ),
            java::Lookup::Local(_) => None,
        }
    })();
    Response::new_ok(id, answer)
}

fn refresh(indices: &[Index], uri: &Url) {
    if let Some(path) = normalized_uri(uri) {
        for index in indices.iter().filter(|index| path.starts_with(&index.root)) {
            index.refresh(path.clone());
        }
    }
}

fn replace(overlays: &mut HashMap<PathBuf, String>, uri: &Url, source: String) {
    if let Some(path) = normalized_uri(uri) {
        if source.len() as u64 > index::MAX_SOURCE {
            overlays.remove(&path);
        } else if overlays.len() < MAX_OVERLAYS || overlays.contains_key(&path) {
            overlays.insert(path, source);
        }
    }
}

fn notification(indices: &[Index], overlays: &mut HashMap<PathBuf, String>, note: Notification) {
    match note.method.as_str() {
        "textDocument/didOpen" => {
            if let Some(params) = decode::<lsp_types::DidOpenTextDocumentParams>(note.params) {
                replace(
                    overlays,
                    &params.text_document.uri,
                    params.text_document.text,
                );
            }
        }
        "textDocument/didChange" => {
            if let Some(params) = decode::<lsp_types::DidChangeTextDocumentParams>(note.params) {
                if let Some(change) = params
                    .content_changes
                    .into_iter()
                    .last()
                    .filter(|change| change.range.is_none())
                {
                    replace(overlays, &params.text_document.uri, change.text);
                }
            }
        }
        "textDocument/didClose" => {
            if let Some(params) = decode::<lsp_types::DidCloseTextDocumentParams>(note.params) {
                if let Some(path) = normalized_uri(&params.text_document.uri) {
                    overlays.remove(&path);
                }
            }
        }
        "textDocument/didSave" => {
            if let Some(params) = decode::<lsp_types::DidSaveTextDocumentParams>(note.params) {
                refresh(indices, &params.text_document.uri);
            }
        }
        "workspace/didChangeWatchedFiles" => {
            if let Some(params) = decode::<lsp_types::DidChangeWatchedFilesParams>(note.params) {
                for change in params.changes {
                    refresh(indices, &change.uri);
                }
            }
        }
        _ => {}
    }
}

fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let (connection, threads) = Connection::stdio();
    let params: InitializeParams = serde_json::from_value(connection.initialize(json!({
        "positionEncoding":"utf-16",
        "definitionProvider":true,
        "textDocumentSync":{"openClose":true,"change":1,"save":true}
    }))?)?;
    let mut roots: Vec<_> = params
        .workspace_folders
        .into_iter()
        .flatten()
        .filter_map(|folder| normalized_uri(&folder.uri))
        .collect();
    #[allow(deprecated)]
    if roots.is_empty() {
        if let Some(root) = params.root_uri.as_ref().and_then(normalized_uri) {
            roots.push(root);
        }
    }
    roots.retain(|path| path.is_dir());
    roots.sort();
    roots.dedup();
    roots.truncate(16);
    let indices: Vec<_> = roots
        .iter()
        .map(|root| {
            let excluded = roots
                .iter()
                .filter(|other| *other != root && other.starts_with(root))
                .cloned()
                .collect();
            Index::start(root.clone(), excluded)
        })
        .collect();
    let mut parser = java::parser();
    let mut overlays = HashMap::new();
    for message in &connection.receiver {
        match message {
            Message::Request(request) => {
                if connection.handle_shutdown(&request)? {
                    break;
                }
                let response = if request.method == "textDocument/definition" {
                    definition(&indices, &overlays, &mut parser, request)
                } else {
                    Response::new_err(
                        request.id,
                        lsp_server::ErrorCode::MethodNotFound as i32,
                        "Unsupported request".to_owned(),
                    )
                };
                connection.sender.send(Message::Response(response))?;
            }
            Message::Notification(note) => notification(&indices, &mut overlays, note),
            Message::Response(_) => {}
        }
    }
    drop(connection);
    threads.join()?;
    Ok(())
}
