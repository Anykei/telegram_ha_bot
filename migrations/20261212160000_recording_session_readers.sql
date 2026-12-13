CREATE TABLE recording_session_readers (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id INTEGER NOT NULL REFERENCES camera_recording_sessions(id)
);
CREATE INDEX recording_session_readers_session ON recording_session_readers(session_id);
