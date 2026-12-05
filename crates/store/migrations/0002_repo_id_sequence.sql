-- Preserve the highest allocated repo ID after repos are removed.
CREATE TABLE sequences (
    name  TEXT PRIMARY KEY,
    value INTEGER NOT NULL
);

INSERT INTO sequences(name, value) VALUES ('repos', COALESCE((SELECT MAX(id) FROM repos), 0));
