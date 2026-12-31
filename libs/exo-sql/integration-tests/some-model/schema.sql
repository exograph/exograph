CREATE TABLE users (
    id SERIAL PRIMARY KEY,
    name TEXT NOT NULL
);

CREATE TABLE teams (
    id SERIAL PRIMARY KEY,
    name TEXT NOT NULL,
    active BOOLEAN NOT NULL
);

CREATE TABLE members (
    id SERIAL PRIMARY KEY,
    team_id INT REFERENCES teams(id),
    user_id INT REFERENCES users(id),
    active BOOLEAN
);

CREATE TABLE docs (
    id SERIAL PRIMARY KEY,
    name TEXT NOT NULL,
    team_id INT REFERENCES teams(id)
);

CREATE TABLE employees (
    id SERIAL PRIMARY KEY,
    name TEXT NOT NULL,
    manager_id INT REFERENCES employees(id)
);

CREATE TABLE proposals (
    id SERIAL PRIMARY KEY,
    name TEXT NOT NULL,
    team_id INT REFERENCES teams(id),
    review_team_id INT REFERENCES teams(id)
);
