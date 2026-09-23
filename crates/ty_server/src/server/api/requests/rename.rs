use std::borrow::Cow;
use std::collections::HashMap;

use lsp_types::{
    AnnotatedTextEdit, ChangeAnnotation, DocumentChange, Edit,
    OptionalVersionedTextDocumentIdentifier, RenameParams, RenameRequest, TextDocumentEdit,
    TextDocumentIdentifier, TextEdit, Uri, WorkspaceEdit,
};
use ty_ide::{RangedValue, rename};
use ty_project::{ProjectDatabase, SemanticDb as _};

use crate::document::{PositionExt, extend_lsp_edits};
use crate::server::api::traits::{
    BackgroundDocumentRequestHandler, RequestHandler, RetriableRequestHandler,
};
use crate::session::client::Client;
use crate::session::index::DocumentError;
use crate::session::{DocumentRequestTarget, DocumentSnapshot, Session};

pub(crate) struct RenameRequestHandler;

impl RequestHandler for RenameRequestHandler {
    type RequestType = RenameRequest;
}

impl BackgroundDocumentRequestHandler for RenameRequestHandler {
    fn document_uri(params: &RenameParams) -> Cow<'_, Uri> {
        Cow::Borrowed(&params.text_document_position_params.text_document.uri)
    }

    fn snapshot_document(session: &Session, uri: &Uri) -> Result<DocumentSnapshot, DocumentError> {
        session.snapshot_document_with_open_files(uri, |document, _| document.is_open())
    }

    fn run_with_snapshot(
        db: &ProjectDatabase,
        snapshot: &DocumentSnapshot,
        _client: &Client,
        params: RenameParams,
    ) -> crate::server::Result<Option<WorkspaceEdit>> {
        if snapshot
            .workspace_settings()
            .is_language_services_disabled()
        {
            return Ok(None);
        }

        let Some(file) = snapshot.document().to_notebook_or_file(db) else {
            return Ok(None);
        };

        let Some(offset) = params.text_document_position_params.position.to_text_size(
            db,
            file,
            snapshot.document().uri(),
            snapshot.encoding(),
        ) else {
            return Ok(None);
        };

        let Some(rename_results) = rename(
            db,
            db.program_file(file),
            offset,
            &params.new_name,
            snapshot.open_files(),
        ) else {
            return Ok(None);
        };

        check_confirmation(snapshot, rename_results.requires_confirmation)?;
        let edits = rename_results
            .locations
            .into_iter()
            .map(|reference| RangedValue {
                range: reference.file_range(),
                value: params.new_name.as_str(),
            });
        let mut changes = HashMap::new();
        extend_lsp_edits(db, snapshot.encoding(), edits, &mut changes);

        if changes.is_empty() {
            return Ok(None);
        }

        let edit = if rename_results.requires_confirmation {
            annotated_rename(snapshot.document(), changes)
        } else {
            WorkspaceEdit::new(Some(changes), None, None)
        };
        Ok(Some(edit))
    }
}

impl RetriableRequestHandler for RenameRequestHandler {}

/// Rejects a partial rename when the client cannot ask the user to confirm it.
pub(super) fn check_confirmation(
    snapshot: &DocumentSnapshot,
    requires_confirmation: bool,
) -> crate::server::Result<()> {
    if requires_confirmation
        && !snapshot
            .resolved_client_capabilities()
            .supports_rename_confirmation()
    {
        return Err(crate::server::Error {
            code: lsp_server::ErrorCode::RequestFailed,
            error: anyhow::anyhow!(
                "Renaming this symbol may affect other files. Your editor cannot confirm a rename limited to this file."
            ),
        });
    }
    Ok(())
}

fn annotated_rename(
    document: &DocumentRequestTarget,
    changes: HashMap<Uri, Vec<TextEdit>>,
) -> WorkspaceEdit {
    let annotation_id = "rename-in-file";
    let document_changes = changes
        .into_iter()
        .map(|(uri, edits)| {
            let version = match document {
                DocumentRequestTarget::Open(handle) if handle.uri() == &uri => {
                    Some(handle.version())
                }
                _ => None,
            };
            DocumentChange::TextDocumentEdit(TextDocumentEdit::new(
                OptionalVersionedTextDocumentIdentifier::new(
                    version,
                    TextDocumentIdentifier::new(uri),
                ),
                edits
                    .into_iter()
                    .map(|edit| {
                        Edit::AnnotatedTextEdit(AnnotatedTextEdit::new(
                            annotation_id.to_string(),
                            edit,
                        ))
                    })
                    .collect(),
            ))
        })
        .collect();

    WorkspaceEdit::new(
        None,
        Some(document_changes),
        Some(HashMap::from([(
            annotation_id.to_string(),
            ChangeAnnotation::new(
                "Rename in this file only".to_string(),
                Some(true),
                Some("References in other files may need updating.".to_string()),
            ),
        )])),
    )
}
