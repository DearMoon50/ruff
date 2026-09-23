use crate::notebook::NotebookBuilder;
use crate::{AwaitResponseError, TestServerBuilder};
use insta::assert_json_snapshot;
use lsp_types::{
    LspRequestMethod, MessageDirection, Position, PrepareRenameParams, PrepareRenameRequest, Range,
    RenameParams, RenameRequest, Request, TextDocumentIdentifier, TextDocumentPositionParams,
    WorkDoneProgressParams,
};
use ruff_db::system::SystemPath;
use serde_json::{Value, json};

#[test]
fn text_document() -> anyhow::Result<()> {
    let mut server = TestServerBuilder::new()?
        .with_file("foo.py", "")?
        .with_workspace(SystemPath::new(""), None)?
        .build()
        .wait_until_workspaces_are_initialized();

    server.open_text_document(
        "foo.py",
        r#"def test(): ...

test()
"#,
        1,
    );

    let edits = server
        .rename(
            &server.file_uri("foo.py"),
            lsp_types::Position {
                line: 0,
                character: 5,
            },
            "new_name",
        )
        .expect("Can rename `test` function");

    assert_json_snapshot!(edits);

    Ok(())
}

#[test]
fn notebook() -> anyhow::Result<()> {
    let mut server = TestServerBuilder::new()?
        .with_file("test.ipynb", "")?
        .build()
        .wait_until_workspaces_are_initialized();

    let mut builder = NotebookBuilder::virtual_file("test.ipynb");
    builder.add_python_cell(
        r#"from typing import Literal

type Style = Literal["italic", "bold", "underline"]"#,
    );

    let cell2 = builder.add_python_cell(
        r#"def with_style(line: str, word, style: Style) -> str:
    if style == "italic":
        return line.replace(word, f"*{word}*")
    elif style == "bold":
        return line.replace(word, f"__{word}__")

    position = line.find(word)
    output = line + "\n"
    output += " " * position
    output += "-" * len(word)
"#,
    );

    builder.open(&mut server);

    let edits = server
        .rename(
            &cell2,
            lsp_types::Position {
                line: 0,
                character: 16,
            },
            "text",
        )
        .expect("Can rename `line` parameter");

    assert_json_snapshot!(edits);

    server.collect_publish_diagnostic_notifications(2);
    Ok(())
}

#[test]
fn folderless_rename_can_update_function_local_names_without_confirmation() -> anyhow::Result<()> {
    let contents =
        "def outer(value, /):\n    def inner(): return value\n    inner = inner\n    return inner";
    let mut server = TestServerBuilder::new()?
        .with_file("example.py", contents)?
        .build()
        .wait_until_workspaces_are_initialized();
    server.open_text_document("example.py", contents, 1);

    let uri = server.file_uri("example.py");
    for (position, expected_count) in [(Position::new(0, 10), 2), (Position::new(1, 8), 4)] {
        let edit = server
            .rename(&uri, position, "updated")
            .map_err(|()| anyhow::anyhow!("Cannot rename local name at {position:?}"))?
            .ok_or_else(|| anyhow::anyhow!("Missing rename edits at {position:?}"))?;
        let changes = edit.changes.unwrap_or_default();
        assert_eq!(changes[&uri].len(), expected_count, "{position:?}");
        assert_eq!(edit.change_annotations, None);
    }
    Ok(())
}

#[test]
fn rename_in_excluded_file_requires_confirmation_and_edits_that_file_only() -> anyhow::Result<()> {
    let mut server = TestServerBuilder::new()?
        .with_client_capabilities(serde_json::from_value(json!({
            "textDocument": { "diagnostic": {}, "rename": { "honorsChangeAnnotations": true } },
            "workspace": {
                "configuration": true,
                "workspaceEdit": { "documentChanges": true, "changeAnnotationSupport": {} }
            }
        }))?)
        .with_workspace(SystemPath::new(""), None)?
        .with_files([
            ("ty.toml", "[src]\nexclude = ['a.py']"),
            ("a.py", "a = 1"),
            ("caller.py", "from a import a"),
        ])?
        .build()
        .wait_until_workspaces_are_initialized();
    server.open_text_document("a.py", "a = 1\nprint(a)", 1);
    server.open_text_document("caller.py", "from a import a", 1);

    let uri = server.file_uri("a.py");
    let target = TextDocumentPositionParams::new(
        TextDocumentIdentifier::new(uri.clone()),
        Position::new(0, 0),
    );
    let prepared = server.send_request_await::<PrepareRenameRequest>(PrepareRenameParams {
        text_document_position_params: target.clone(),
        work_done_progress_params: WorkDoneProgressParams::default(),
    });
    assert!(prepared.is_some());

    let edit = server.send_request_await::<RawRenameRequest>(RenameParams {
        text_document_position_params: target,
        new_name: "value".to_string(),
        work_done_progress_params: WorkDoneProgressParams::default(),
    });
    assert_eq!(edit["changes"], Value::Null);
    let changes = edit["documentChanges"].as_array().map(Vec::as_slice);
    let Some([change]) = changes else {
        anyhow::bail!("Expected edits to a.py only, got {edit}");
    };
    assert_eq!(change["textDocument"], json!({ "uri": uri, "version": 1 }));
    let expected = [(0, 0), (1, 6)].map(|(line, column)| {
        json!({
            "annotationId": "rename-in-file",
            "range": Range::new(Position::new(line, column), Position::new(line, column + 1)),
            "newText": "value",
        })
    });
    assert_eq!(change["edits"], json!(expected));
    assert_eq!(
        edit["changeAnnotations"]["rename-in-file"]["needsConfirmation"],
        true
    );
    Ok(())
}

#[test]
fn folderless_rename_explains_when_the_editor_cannot_confirm() -> anyhow::Result<()> {
    let contents =
        "a = 1\ndef set_value(value):\n    global a\n    a = value\nf = lambda name: name";
    let mut server = TestServerBuilder::new()?
        .with_file("a.py", contents)?
        .build()
        .wait_until_workspaces_are_initialized();
    server.open_text_document("a.py", contents, 1);

    for position in [
        Position::new(0, 0),
        Position::new(1, 15),
        Position::new(3, 4),
        Position::new(4, 11),
    ] {
        let target = TextDocumentPositionParams::new(
            TextDocumentIdentifier::new(server.file_uri("a.py")),
            position,
        );
        let prepare = server.send_request::<PrepareRenameRequest>(PrepareRenameParams {
            text_document_position_params: target.clone(),
            work_done_progress_params: WorkDoneProgressParams::default(),
        });
        let prepare = server.try_await_response::<PrepareRenameRequest>(&prepare, None);

        let rename = server.send_request::<RenameRequest>(RenameParams {
            text_document_position_params: target,
            new_name: "updated".to_string(),
            work_done_progress_params: WorkDoneProgressParams::default(),
        });
        let rename = server.try_await_response::<RenameRequest>(&rename, None);

        for result in [prepare.map(|_| ()), rename.map(|_| ())] {
            let Err(AwaitResponseError::RequestFailed(error)) = result else {
                anyhow::bail!("Expected a rename refusal at {position:?}, got {result:?}");
            };
            assert_eq!(error.code, lsp_server::ErrorCode::RequestFailed as i32);
            assert!(
                error.message.contains("cannot confirm"),
                "{}",
                error.message
            );
        }
    }
    Ok(())
}

// Deserialize the raw response so the LSP types cannot discard the annotation IDs.
enum RawRenameRequest {}

impl Request for RawRenameRequest {
    const METHOD: LspRequestMethod<'static> = RenameRequest::METHOD;
    const MESSAGE_DIRECTION: MessageDirection = RenameRequest::MESSAGE_DIRECTION;

    type Params = RenameParams;
    type Result = Value;
}
