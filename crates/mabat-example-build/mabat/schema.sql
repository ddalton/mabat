CREATE TABLE person (
    id BIGINT PRIMARY KEY,
    name VARCHAR(100) NOT NULL
);
CREATE TABLE project (
    id INTEGER PRIMARY KEY,
    name VARCHAR(100) NOT NULL,
    description TEXT,
    archived BOOLEAN NOT NULL DEFAULT 0,
    owner_id BIGINT REFERENCES person (id)
);
CREATE TABLE task (
    id BIGINT PRIMARY KEY,
    project_id BIGINT NOT NULL REFERENCES project (id),
    title VARCHAR(200) NOT NULL,
    done BOOLEAN NOT NULL
);
