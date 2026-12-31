INSERT INTO users (id, name) VALUES (1, 'alice'), (2, 'bob'), (3, 'carol');

INSERT INTO teams (id, name, active) VALUES (1, 'team1', true), (2, 'team2', true), (3, 'team3', false);

-- team1 has alice and bob; team2 has bob (inactive) and carol (unknown activity); team3 has no members.
-- Member 4 has no team, so a NOT IN over member team ids would be null for every team.
INSERT INTO members (id, team_id, user_id, active) VALUES
    (1, 1, 1, true),
    (2, 1, 2, true),
    (3, 2, 2, false),
    (4, NULL, 1, true),
    (5, 2, 3, NULL);

INSERT INTO docs (id, name, team_id) VALUES (1, 'd1-for-team1', 1), (2, 'd2-for-team2', 2), (3, 'd3-for-team3', 3), (4, 'd4-for-no-team', NULL);

-- ceo manages vp, who manages eng1 and eng2
INSERT INTO employees (id, name, manager_id) VALUES
    (1, 'ceo', NULL),
    (2, 'vp', 1),
    (3, 'eng1', 2),
    (4, 'eng2', 2);

-- Reviewed by an active team (p1, p4), the inactive team3 (p2), or no team (p3)
INSERT INTO proposals (id, name, team_id, review_team_id) VALUES
    (1, 'p1-for-team1-review-team2', 1, 2),
    (2, 'p2-for-team1-review-team3', 1, 3),
    (3, 'p3-for-team1-no-review-team', 1, NULL),
    (4, 'p4-for-team2-review-team1', 2, 1);
