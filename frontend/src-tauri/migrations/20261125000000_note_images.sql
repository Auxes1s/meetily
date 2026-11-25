CREATE TABLE note_images (
    id TEXT PRIMARY KEY NOT NULL,
    mime_type TEXT NOT NULL,
    bytes BLOB NOT NULL
);

CREATE TABLE meeting_note_images (
    meeting_id TEXT NOT NULL REFERENCES meetings(id) ON DELETE CASCADE,
    image_id TEXT NOT NULL REFERENCES note_images(id),
    PRIMARY KEY (meeting_id, image_id)
);
CREATE INDEX meeting_note_images_image_owner ON meeting_note_images(image_id);

CREATE TRIGGER delete_unowned_note_image AFTER DELETE ON meeting_note_images
WHEN NOT EXISTS (SELECT 1 FROM meeting_note_images WHERE image_id = OLD.image_id)
BEGIN
    DELETE FROM note_images WHERE id = OLD.image_id;
END;
