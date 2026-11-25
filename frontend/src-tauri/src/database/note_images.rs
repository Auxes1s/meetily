use super::{deletion, export, notes_commands::NotesError};
use crate::state::AppState;
use base64::{engine::general_purpose::STANDARD, Engine};
use futures_util::TryStreamExt;
use serde::{Serialize, Serializer};
use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlx::{FromRow, SqliteConnection, SqlitePool};
use std::{collections::BTreeSet, fs, io::Write, path::Path};

const IMAGE_PREFIX: &str = "meetily-image://";
const MAX_IMAGE_BYTES: usize = 20 * 1024 * 1024;

fn valid_id(id: &str) -> bool {
    id.split_once('.').is_some_and(|(digest, extension)| {
        digest.len() == 64
            && digest
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
            && matches!(extension, "png" | "jpg" | "webp")
    })
}

fn image_ids(blocks: &[Value]) -> BTreeSet<&str> {
    fn collect<'a>(blocks: &'a [Value], ids: &mut BTreeSet<&'a str>) {
        for block in blocks {
            if block.get("type").and_then(Value::as_str) == Some("image") {
                if let Some(id) = block
                    .pointer("/props/url")
                    .and_then(Value::as_str)
                    .and_then(|url| url.strip_prefix(IMAGE_PREFIX))
                    .filter(|id| valid_id(id))
                {
                    ids.insert(id);
                }
            }
            if let Some(children) = block.get("children").and_then(Value::as_array) {
                collect(children, ids);
            }
        }
    }
    let mut ids = BTreeSet::new();
    collect(blocks, &mut ids);
    ids
}

#[derive(Debug, FromRow, Serialize)]
pub(super) struct StoredImage {
    id: String,
    mime_type: String,
    #[serde(rename = "data_base64", serialize_with = "encode_image")]
    bytes: Vec<u8>,
}

fn encode_image<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&STANDARD.encode(bytes))
}

fn image_type(bytes: &[u8]) -> Option<(&'static str, &'static str)> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some(("png", "image/png"))
    } else if bytes.starts_with(b"\xff\xd8\xff") {
        Some(("jpg", "image/jpeg"))
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        Some(("webp", "image/webp"))
    } else {
        None
    }
}

async fn import_image(
    pool: &SqlitePool,
    meeting_id: &str,
    bytes: Vec<u8>,
) -> Result<String, NotesError> {
    if bytes.len() > MAX_IMAGE_BYTES {
        return Err(NotesError::new(
            "invalid_image",
            "Choose an image that is 20 MiB or smaller.",
        ));
    }
    let (extension, mime_type) = image_type(&bytes)
        .ok_or_else(|| NotesError::new("invalid_image", "Choose a PNG, JPEG, or WebP image."))?;
    let id = format!("{:x}.{extension}", Sha256::digest(&bytes));
    let _lease = deletion::acquire_meeting_artifact_write(pool, meeting_id)
        .await
        .map_err(|error| NotesError::new("not_found", error))?;
    let mut tx = pool.begin().await?;
    sqlx::query("INSERT OR IGNORE INTO note_images (id, mime_type, bytes) VALUES (?, ?, ?)")
        .bind(&id)
        .bind(mime_type)
        .bind(bytes)
        .execute(&mut *tx)
        .await?;
    sqlx::query("INSERT OR IGNORE INTO meeting_note_images (meeting_id, image_id) VALUES (?, ?)")
        .bind(meeting_id)
        .bind(&id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(id)
}

#[tauri::command]
pub(crate) async fn api_import_note_image(
    state: tauri::State<'_, AppState>,
    meeting_id: String,
    data_base64: String,
) -> Result<String, NotesError> {
    if data_base64.len() > MAX_IMAGE_BYTES.div_ceil(3) * 4 {
        return Err(NotesError::new(
            "invalid_image",
            "Choose an image that is 20 MiB or smaller.",
        ));
    }
    let bytes = STANDARD
        .decode(data_base64)
        .map_err(|_| NotesError::new("invalid_image", "The image file could not be read."))?;
    import_image(state.db_manager.pool(), &meeting_id, bytes).await
}

async fn read_image(pool: &SqlitePool, image_id: &str) -> Result<Vec<u8>, NotesError> {
    if !valid_id(image_id) {
        return Err(NotesError::new("not_found", "Image unavailable."));
    }
    sqlx::query_scalar(
        "SELECT bytes FROM note_images WHERE id = ? AND EXISTS (
            SELECT 1 FROM meeting_note_images o JOIN meetings m ON m.id = o.meeting_id
            WHERE o.image_id = note_images.id AND m.status <> 'deleting'
        )",
    )
    .bind(image_id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| NotesError::new("not_found", "Image unavailable."))
}

#[tauri::command]
pub(crate) async fn api_get_note_image(
    state: tauri::State<'_, AppState>,
    image_id: String,
) -> Result<tauri::ipc::Response, NotesError> {
    Ok(tauri::ipc::Response::new(
        read_image(state.db_manager.pool(), &image_id).await?,
    ))
}

/// Give a copied block independent ownership in the same transaction as its note.
pub(super) async fn attach_references(
    db: &mut SqliteConnection,
    meeting_id: &str,
    blocks: &[Value],
) -> Result<(), sqlx::Error> {
    for id in image_ids(blocks) {
        sqlx::query(
            "INSERT OR IGNORE INTO meeting_note_images (meeting_id, image_id)
             SELECT ?, o.image_id FROM meeting_note_images o JOIN meetings m ON m.id = o.meeting_id
             WHERE o.image_id = ? AND m.status <> 'deleting' LIMIT 1",
        )
        .bind(meeting_id)
        .bind(id)
        .execute(&mut *db)
        .await?;
    }
    Ok(())
}

pub(super) async fn read_references(
    db: &mut SqliteConnection,
    meeting_id: &str,
    blocks: &[Value],
    warnings: &mut Vec<String>,
) -> Result<Vec<StoredImage>, sqlx::Error> {
    let mut images = Vec::new();
    for id in image_ids(blocks) {
        let image = sqlx::query_as(
            "SELECT i.id, i.mime_type, i.bytes FROM note_images i
             JOIN meeting_note_images o ON o.image_id = i.id WHERE o.meeting_id = ? AND i.id = ?",
        )
        .bind(meeting_id)
        .bind(id)
        .fetch_optional(&mut *db)
        .await?;
        match image {
            Some(image) => images.push(image),
            None => warnings.push(format!("Original note image {id} is unavailable.")),
        }
    }
    Ok(images)
}

/// Compare retained images across deletion while reading one image at a time.
pub(super) async fn retained_fingerprints(
    db: &mut SqliteConnection,
    meeting_id: &str,
) -> Result<Vec<String>, sqlx::Error> {
    let mut images = sqlx::query_as::<_, StoredImage>(
        "SELECT id, mime_type, bytes FROM note_images i
         WHERE NOT EXISTS (
             SELECT 1 FROM meeting_note_images owner
             WHERE owner.image_id = i.id AND owner.meeting_id = ?1 AND NOT EXISTS (
                 SELECT 1 FROM meeting_note_images other
                 WHERE other.image_id = i.id AND other.meeting_id <> ?1
             )
         ) ORDER BY id",
    )
    .bind(meeting_id)
    .fetch(db);
    let mut fingerprints = Vec::new();
    while let Some(image) = images.try_next().await? {
        fingerprints.push(format!(
            "{} {} {:x}",
            image.id,
            image.mime_type,
            Sha256::digest(image.bytes)
        ));
    }
    Ok(fingerprints)
}

pub(super) struct MarkdownImages<'a> {
    markdown: String,
    folder: String,
    images: Vec<&'a StoredImage>,
}

impl<'a> MarkdownImages<'a> {
    pub(super) fn new(markdown: &str, images: &'a [StoredImage]) -> Self {
        let folder = format!("note-images-{}", uuid::Uuid::new_v4());
        let by_id: std::collections::HashMap<_, _> = images
            .iter()
            .map(|image| (image.id.as_str(), image))
            .collect();
        let mut included = BTreeSet::new();
        let mut missing = false;
        let destinations =
            regex::Regex::new(r"\]\(<?meetily-image://([0-9a-f]{64}\.(?:png|jpg|webp))>?\)")
                .expect("valid managed image destination pattern");
        let markdown = destinations
            .replace_all(markdown, |capture: &regex::Captures<'_>| {
                let id = capture.get(1).expect("managed image ID capture").as_str();
                if let Some(&image) = by_id.get(id) {
                    included.insert(image.id.as_str());
                    format!("]({folder}/{id})")
                } else {
                    missing = true;
                    "](#image-unavailable)".into()
                }
            })
            .into_owned();
        let markdown = if missing {
            format!("{markdown}\n\n> Some images in these notes are unavailable.\n")
        } else {
            markdown
        };
        let images = included.into_iter().map(|id| by_id[id]).collect();
        Self {
            markdown,
            folder,
            images,
        }
    }

    pub(super) fn write_to(self, path: &Path) -> Result<Option<String>, export::ExportError> {
        if self.images.is_empty() {
            export::atomic_write(path, self.markdown.as_bytes())?;
            return Ok(None);
        }
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let folder = parent.join(&self.folder);
        let write_error = |_: std::io::Error| {
            export::ExportError::new(
                "write",
                "The image folder could not be saved. Check the destination and available space.",
            )
        };
        fs::create_dir(&folder).map_err(write_error)?;
        let result = (|| {
            for image in self.images {
                let mut file = fs::File::create_new(folder.join(&image.id)).map_err(write_error)?;
                file.write_all(&image.bytes).map_err(write_error)?;
                file.sync_all().map_err(write_error)?;
            }
            #[cfg(unix)]
            fs::File::open(&folder)
                .and_then(|dir| dir.sync_all())
                .map_err(write_error)?;
            export::atomic_write(path, self.markdown.as_bytes())
        })();
        if result.is_err() {
            let _ = fs::remove_dir_all(folder);
        }
        result.map(|()| Some(self.folder))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::notes_commands::{save, NotesSave};
    use serde_json::json;
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

    const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC";
    const UNUSED_PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGNg+M8AAAICAQB7CYF4AAAAAElFTkSuQmCC";

    async fn fixture() -> (tempfile::TempDir, SqlitePool) {
        let data = tempfile::tempdir().unwrap();
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(data.path().join("meeting_minutes.sqlite"))
                    .create_if_missing(true),
            )
            .await
            .unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        for id in ["original", "copy"] {
            sqlx::query("INSERT INTO meetings (id, title, status, created_at, updated_at) VALUES (?, ?, 'draft', 'now', 'now')")
                .bind(id).bind(id).execute(&pool).await.unwrap();
        }
        (data, pool)
    }

    async fn delete_meeting(pool: &SqlitePool, id: &str, app_data: &Path) {
        let job = deletion::begin(pool, id).await.unwrap();
        let result = deletion::retry(pool, &job.job_id, app_data, &[])
            .await
            .unwrap();
        assert!(result.native_complete, "{:?}", result.last_error);
    }

    #[tokio::test]
    async fn imported_images_survive_a_copied_note_and_export_only_current_references() {
        let (app_data, pool) = fixture().await;
        let bytes = STANDARD.decode(PNG).unwrap();
        assert_eq!(
            import_image(&pool, "original", b"not an image".to_vec())
                .await
                .unwrap_err()
                .code,
            "invalid_image"
        );
        let id = import_image(&pool, "original", bytes.clone())
            .await
            .unwrap();
        assert_eq!(
            import_image(&pool, "original", bytes.clone())
                .await
                .unwrap(),
            id
        );
        let unused = import_image(&pool, "original", STANDARD.decode(UNUSED_PNG).unwrap())
            .await
            .unwrap();
        let url = format!("{IMAGE_PREFIX}{id}");
        let markdown = format!("Before\n\n![Screenshot]({url})\n\nAfter");
        let blocks = json!([{"id":"paragraph","type":"paragraph","children":[
            {"id":"screenshot","type":"image","props":{"url":url},"children":[]}
        ]}]);
        for meeting_id in ["original", "copy"] {
            save(
                &pool,
                NotesSave {
                    meeting_id: meeting_id.into(),
                    notes_json: blocks.to_string(),
                    notes_markdown: Some(markdown.clone()),
                    notes_plain_text: Some("Before\nAfter".into()),
                    base_revision: 0,
                    commit_id: uuid::Uuid::new_v4().to_string(),
                    title: None,
                    links: vec![],
                },
            )
            .await
            .unwrap();
        }
        let record = export::read_record(&pool, "original").await.unwrap();
        let value = serde_json::to_value(record).unwrap();
        let exported = value["original_notes"]["images"].as_array().unwrap();
        assert_eq!(
            exported.as_slice(),
            [json!({"id":id,"mime_type":"image/png","data_base64":PNG})]
        );
        let backups = app_data.path().join("meeting_minutes.sqlite.backups");
        fs::create_dir(&backups).unwrap();
        let snapshot = backups.join("images.sqlite");
        sqlx::query("VACUUM INTO ?")
            .bind(snapshot.to_str().unwrap())
            .execute(&pool)
            .await
            .unwrap();

        delete_meeting(&pool, "original", app_data.path()).await;
        assert_eq!(read_image(&pool, &id).await.unwrap(), bytes);
        assert_eq!(
            read_image(&pool, &unused).await.unwrap_err().code,
            "not_found"
        );

        let backup = SqlitePool::connect_with(
            SqliteConnectOptions::new()
                .filename(&snapshot)
                .read_only(true),
        )
        .await
        .unwrap();
        assert_eq!(read_image(&backup, &id).await.unwrap(), bytes);
        assert_eq!(
            read_image(&backup, &unused).await.unwrap_err().code,
            "not_found"
        );
        backup.close().await;

        let record = export::read_record(&pool, "copy").await.unwrap();
        let assets = record.original_notes.unwrap().images;
        let directory = tempfile::tempdir().unwrap();
        let bundle = MarkdownImages::new(&markdown, &assets);
        let relative_image = format!("{}/{id}", bundle.folder);
        let output = directory.path().join("notes.md");
        let folder = bundle.folder.clone();
        assert_eq!(bundle.write_to(&output).unwrap(), Some(folder));
        assert_eq!(
            fs::read(directory.path().join(&relative_image)).unwrap(),
            bytes
        );
        assert_eq!(
            fs::read_to_string(&output).unwrap(),
            markdown.replace(&url, &relative_image)
        );

        let blocked = directory.path().join("blocked.md");
        fs::create_dir(&blocked).unwrap();
        let bundle = MarkdownImages::new(&markdown, &assets);
        let failed_folder = directory.path().join(&bundle.folder);
        assert!(bundle.write_to(&blocked).is_err());
        assert!(!failed_folder.exists());

        delete_meeting(&pool, "copy", app_data.path()).await;
        assert_eq!(read_image(&pool, &id).await.unwrap_err().code, "not_found");
        let backup = SqlitePool::connect_with(
            SqliteConnectOptions::new()
                .filename(snapshot)
                .read_only(true),
        )
        .await
        .unwrap();
        assert_eq!(
            read_image(&backup, &id).await.unwrap_err().code,
            "not_found"
        );
        assert_eq!(
            import_image(&pool, "copy", bytes).await.unwrap_err().code,
            "not_found"
        );
    }
}
