-- Stage series (02-world-data.md §5). Table series_overrides (work, name, position) is filled
-- from series-overrides.toml before this runs.

-- 1. Goodreads: the book's first series id; the position from "(Name, #3)" at the end of its
--    title. Majority over the books of the work's Goodreads works.
CREATE OR REPLACE TABLE series_gr AS
WITH books AS (
    SELECT m.ol_work AS work, b.series[1] AS series_id,
           TRY_CAST(regexp_extract(b.title, '#([0-9]+(?:\.[0-9]+)?)\)\s*$', 1) AS DOUBLE) AS position,
           b.ratings_count
    FROM gr_books b JOIN gr_work_map m ON m.gr_work = b.work_id
    WHERE len(b.series) > 0
),
best AS (
    SELECT work, series_id
    FROM (SELECT work, series_id, row_number() OVER (PARTITION BY work ORDER BY count(*) DESC, sum(ratings_count) DESC, series_id) AS rank
          FROM books GROUP BY work, series_id)
    WHERE rank = 1
)
SELECT b.work, b.series_id, s.title AS name, series_norm(s.title) AS norm,
       (SELECT mode(x.position) FROM books x WHERE x.work = b.work AND x.series_id = b.series_id AND x.position IS NOT NULL) AS position
FROM best b JOIN gr_series s ON s.series_id = b.series_id
WHERE s.title IS NOT NULL;

-- 2. Open Library edition strings, parsed. Per work the most common (name, number), over its
--    English editions when it has any, else over all.
CREATE OR REPLACE TABLE series_ol AS
WITH parsed AS (
    SELECT e.work, list_contains(e.languages, 'eng') AS english, series_parse(s) AS p
    FROM ol_editions e, unnest(e.series) AS t(s)
    WHERE e.work IS NOT NULL
),
named AS (
    SELECT work, english, p.name AS name, series_norm(p.name) AS norm, p.number AS number
    FROM parsed WHERE series_norm(p.name) <> ''
),
-- A work with English editions counts only those: other languages' strings are mostly
-- publishers' collections ("Klub čtenářů -- svazek 639").
english_works AS (
    SELECT DISTINCT work FROM ol_editions WHERE list_contains(languages, 'eng')
),
scoped AS (
    SELECT * FROM named n
    WHERE english OR n.work NOT IN (SELECT work FROM english_works)
)
SELECT work, norm, name, number
FROM (SELECT work, norm, number, mode(name) AS name,
             row_number() OVER (PARTITION BY work ORDER BY count(*) DESC, number IS NULL, norm) AS rank
      FROM scoped GROUP BY work, norm, number)
WHERE rank = 1;

-- 3. Merge. A series is its normalised name and an author, whichever source names it: the
--    Goodreads dump gives one series many ids (each Harry Potter book its own), so ids are not
--    keys. A work's Goodreads series wins over its Open Library string.
CREATE OR REPLACE TABLE series_named AS
SELECT g.work, g.norm, g.name,
       coalesce(g.position, (SELECT o.number FROM series_ol o WHERE o.work = g.work AND o.norm = g.norm)) AS position,
       0 AS source
FROM series_gr g
WHERE g.norm <> ''
UNION ALL
SELECT o.work, o.norm, o.name, o.number, 1
FROM series_ol o
WHERE o.work NOT IN (SELECT work FROM series_gr WHERE norm <> '');

-- The author a series is keyed by, by name (Open Library has one person under several author
-- records): of the work's authors, the one with the most works under that series name (ties:
-- the first in order). Same name and a shared main author: one series; a name two unrelated
-- authors use: two.
CREATE OR REPLACE TABLE series_work_authors AS
SELECT s.work, s.norm, name_norm(n.name) AS author
FROM series_named s
JOIN (SELECT work, unnest(authors) AS author FROM ol_works) a ON a.work = s.work
JOIN ol_authors n ON n.author = a.author
WHERE name_norm(n.name) <> ''
GROUP BY ALL;

CREATE OR REPLACE TABLE series_authors AS
SELECT norm, author, count(*) AS works FROM series_work_authors GROUP BY ALL;

CREATE OR REPLACE TABLE work_series AS
WITH keyed AS (
    SELECT s.work, s.norm, s.name, s.position, s.source, sa.author
    FROM series_named s
    LEFT JOIN series_work_authors a ON a.work = s.work AND a.norm = s.norm
    LEFT JOIN series_authors sa ON sa.norm = s.norm AND sa.author = a.author
    QUALIFY row_number() OVER (PARTITION BY s.work ORDER BY sa.works DESC NULLS LAST, sa.author) = 1
),
merged AS (
    SELECT work, norm || ':' || coalesce(author, '') AS series_key, name, position, source FROM keyed
),
-- The name shown: the most common over the series' works, Goodreads' first.
names AS (
    SELECT series_key, arg_max(name, (source = 0, n)) AS name
    FROM (SELECT series_key, name, source, count(*) AS n FROM merged GROUP BY ALL)
    GROUP BY series_key
)
-- 4. Overrides win.
SELECT m.work, m.series_key, n.name, m.position
FROM merged m JOIN names n USING (series_key)
WHERE m.work NOT IN (SELECT work FROM series_overrides)
UNION ALL
SELECT work, 'override:' || series_norm(name), name, position FROM series_overrides;
