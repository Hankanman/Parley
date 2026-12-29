use super::transcript_action_items::extract_from_transcript;
use crate::database::repositories::{
    action_item::{
        ActionItemsRepository as Items, NewActionItem, SOURCE_AGENT, SOURCE_MANUAL, SOURCE_SUMMARY,
    },
    meeting::MeetingsRepository,
};
use crate::events::RecordingSink;
use serde_json::json;
use sqlx::{sqlite::SqlitePoolOptions, SqlitePool};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::time::{timeout, Duration};

async fn meeting(windows: usize) -> SqlitePool {
    let db = SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    sqlx::migrate!("./migrations").run(&db).await.unwrap();
    MeetingsRepository::create_recording_meeting(&db, "m", "Standup", None)
        .await
        .unwrap();
    for index in 0..windows {
        sqlx::query(
            "INSERT INTO transcripts (id,meeting_id,transcript,timestamp,sequence_id)
                     VALUES (?, 'm', ?, '2026-01-01', ?)",
        )
        .bind(index.to_string())
        .bind(format!(
            "I will ship the package. {}",
            "filler ".repeat(1200)
        ))
        .bind(index as i64)
        .execute(&db)
        .await
        .unwrap();
    }
    for (source, text) in [
        (SOURCE_MANUAL, "Call back"),
        (SOURCE_AGENT, "Send the slides"),
        (SOURCE_SUMMARY, "Send notes"),
    ] {
        let item = NewActionItem {
            text: text.into(),
            ..Default::default()
        };
        Items::create(&db, "m", &item, source).await.unwrap();
    }
    sqlx::query(
        "UPDATE action_items SET status = 'done', completed_at = '2026-01-02', external_ref = 'ref-1'
         WHERE source = 'summary'",
    )
        .execute(&db)
        .await
        .unwrap();
    db
}

// Exercise the normal provider and storage paths against a local test endpoint.
async fn retry(
    db: &SqlitePool,
    sink: &RecordingSink,
    responses: &[Result<&str, &str>],
) -> Result<usize, String> {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
    sqlx::query(
        "INSERT INTO settings (id,provider,model,whisperModel,customOpenAIConfig)
                 VALUES ('1','custom-openai','fake','fake',?)",
    )
    .bind(json!({"endpoint":endpoint,"model":"fake"}).to_string())
    .execute(db)
    .await
    .unwrap();
    let serve = async move {
        for reply in responses {
            let (socket, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(socket);
            let mut length = 0;
            loop {
                let mut line = String::new();
                assert!(reader.read_line(&mut line).await.unwrap() > 0);
                if line == "\r\n" {
                    break;
                }
                if let Some(size) = line.to_lowercase().strip_prefix("content-length:") {
                    length = size.trim().parse::<usize>().unwrap();
                }
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).await.unwrap();
            let (status, data) = match reply {
                Ok(content) => (
                    "200 OK",
                    json!({"choices":[{"message":{"content":content}}]}).to_string(),
                ),
                Err(status) => (*status, "Request rejected".to_string()),
            };
            let response = format!(
                "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Type: application/json\r\n\
                 Content-Length: {}\r\n\r\n{data}",
                data.len()
            );
            reader
                .get_mut()
                .write_all(response.as_bytes())
                .await
                .unwrap();
        }
    };
    let run = extract_from_transcript(
        sink,
        db,
        "m",
        "custom-openai",
        "fake",
        Some("Send the notes."),
    );
    let (_, result) = timeout(Duration::from_secs(10), async { tokio::join!(serve, run) })
        .await
        .unwrap();
    result
}

#[tokio::test]
async fn bad_second_window_preserves_prior_items_without_summary_fallback() {
    let db = meeting(2).await;
    let sink = RecordingSink::new();
    let before = Items::list_by_meeting(&db, "m").await.unwrap();
    let valid = r#"[{"text":"Ship the package","quote":"I will ship the package."}]"#;
    let error = retry(&db, &sink, &[Ok(valid), Ok("malformed")])
        .await
        .unwrap_err();
    assert!(error.contains("window 2 of 2"), "{error}");
    let after = Items::list_by_meeting(&db, "m").await.unwrap();
    assert_eq!(json!(before), json!(after));
    assert!(sink.payloads("action-items-extracted").is_empty());
}

#[tokio::test]
async fn provider_error_preserves_prior_items() {
    let db = meeting(1).await;
    let sink = RecordingSink::new();
    let before = Items::list_by_meeting(&db, "m").await.unwrap();
    let error = retry(&db, &sink, &[Err("400 Bad Request")])
        .await
        .unwrap_err();
    assert!(error.contains("400"), "{error}");
    let after = Items::list_by_meeting(&db, "m").await.unwrap();
    assert_eq!(json!(before), json!(after));
    assert!(sink.payloads("action-items-extracted").is_empty());
}

#[tokio::test]
async fn valid_empty_result_only_clears_extracted_items() {
    let db = meeting(1).await;
    let sink = RecordingSink::new();
    assert_eq!(retry(&db, &sink, &[Ok("[]")]).await.unwrap(), 0);
    let rows = Items::list_by_meeting(&db, "m").await.unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().any(|row| row.source == SOURCE_AGENT));
    assert!(rows.iter().any(|row| row.source == SOURCE_MANUAL));
    assert_eq!(
        sink.payloads("action-items-extracted"),
        vec![json!({"meeting_id":"m","count":0})]
    );
}

#[tokio::test]
async fn no_transcript_still_uses_summary() {
    let db = meeting(0).await;
    let sink = RecordingSink::new();
    assert_eq!(
        retry(&db, &sink, &[Ok(r#"["Ship the package"]"#)])
            .await
            .unwrap(),
        1
    );
    assert!(Items::list_by_meeting(&db, "m")
        .await
        .unwrap()
        .iter()
        .any(|item| item.text == "Ship the package"));
}
