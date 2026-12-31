CREATE TABLE venues (
    id SERIAL PRIMARY KEY,
    name TEXT NOT NULL,
    parent_venue_id INT REFERENCES venues(id)
);
