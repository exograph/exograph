CREATE TABLE venues (
    id UUID PRIMARY KEY
);

CREATE TABLE concerts (
    id UUID PRIMARY KEY,
    venue_id UUID NOT NULL REFERENCES venues(id)
);
