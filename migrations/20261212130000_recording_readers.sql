CREATE TABLE recording_readers (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    path TEXT NOT NULL REFERENCES recording_files(path)
);
CREATE INDEX recording_readers_path ON recording_readers(path);
