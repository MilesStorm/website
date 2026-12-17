-- Stage evidence (07-engine-v2.md §1, Revision 2): what is known about each catalogue work's
-- content, from every source, with counts: descriptions and tags. The traits are built from the
-- tags, the text embedding from the blurb and the tags. No review text (Revision 2).
-- Sources without data in this build are simply absent (Hardcover until its token, Wikidata).
-- Variables: min_description_chars, max_tags.

-- Descriptions, the longest per (work, source). Goodreads' carry HTML line breaks.
CREATE OR REPLACE TABLE work_descriptions AS
WITH every AS (
    SELECT work, 'openlibrary' AS source, description FROM catalogue WHERE description IS NOT NULL
    UNION ALL
    SELECT m.ol_work, 'goodreads', trim(regexp_replace(regexp_replace(b.description, '<[^>]*>', ' ', 'g'), '\s+', ' ', 'g'))
    FROM gr_books b JOIN gr_work_map m ON m.gr_work = b.work_id
    WHERE b.description IS NOT NULL AND m.ol_work IN (SELECT work FROM catalogue)
    UNION ALL
    SELECT m.work, 'amazon', i.blurb
    FROM amazon_items i JOIN amazon_work_map m ON m.item = i.item
    WHERE i.blurb IS NOT NULL AND m.work IN (SELECT work FROM catalogue)
)
SELECT work, source, arg_max(description, length(description)) AS description
FROM every
WHERE description <> ''
GROUP BY work, source;

-- Tags with how many readers or records carry them: Goodreads shelves (readers who shelved the
-- work so, organisational shelves left out), Amazon categories (the work's items listing them),
-- Open Library subjects (1 each).
CREATE OR REPLACE TABLE work_tags AS
SELECT w.work, 'goodreads' AS source, w.shelf AS tag, w.n::BIGINT AS n
FROM work_shelves w
JOIN shelf_kind k ON k.shelf = w.shelf AND NOT k.organisational
WHERE w.work IN (SELECT work FROM catalogue)
UNION ALL
SELECT m.work, 'amazon', lower(trim(c)), count(*)
FROM amazon_items i JOIN amazon_work_map m ON m.item = i.item, unnest(i.categories) AS t(c)
WHERE m.work IN (SELECT work FROM catalogue) AND trim(c) <> ''
GROUP BY ALL
UNION ALL
SELECT work, 'openlibrary', s, 1
FROM (SELECT DISTINCT work, lower(trim(unnest(subjects))) AS s FROM catalogue)
WHERE s <> '';

-- Per catalogue work: the blurb (Open Library's when long enough, else Goodreads', else
-- Amazon's, else the longest there is) and the strongest tags (Goodreads by readers, then
-- Amazon, then Open Library; each tag once).
CREATE OR REPLACE TABLE evidence AS
WITH blurb AS (
    SELECT work, arg_min(description, (length(description) < getvariable('min_description_chars'),
                                       CASE source WHEN 'openlibrary' THEN 0 WHEN 'goodreads' THEN 1 ELSE 2 END,
                                       -length(description))) AS blurb,
           arg_min(source, (length(description) < getvariable('min_description_chars'),
                            CASE source WHEN 'openlibrary' THEN 0 WHEN 'goodreads' THEN 1 ELSE 2 END,
                            -length(description))) AS blurb_source
    FROM work_descriptions
    GROUP BY work
),
ranked AS (
    SELECT work, tag, CASE source WHEN 'goodreads' THEN 0 WHEN 'amazon' THEN 1 ELSE 2 END AS s, n
    FROM work_tags
    QUALIFY row_number() OVER (PARTITION BY work, tag ORDER BY s, n DESC) = 1
),
tags AS (
    SELECT work, list(tag ORDER BY s, n DESC, tag) AS tags
    FROM (SELECT * FROM ranked QUALIFY row_number() OVER (PARTITION BY work ORDER BY s, n DESC, tag) <= getvariable('max_tags'))
    GROUP BY work
),
counts AS (
    SELECT work, count(*) FILTER (WHERE source = 'goodreads') AS goodreads_tags,
           count(*) FILTER (WHERE source = 'amazon') AS amazon_tags,
           count(*) FILTER (WHERE source = 'openlibrary') AS openlibrary_tags
    FROM work_tags GROUP BY work
)
SELECT c.work, c.title, c.subtitle, b.blurb, b.blurb_source, coalesce(t.tags, []) AS tags,
       coalesce(n.goodreads_tags, 0) AS goodreads_tags, coalesce(n.amazon_tags, 0) AS amazon_tags,
       coalesce(n.openlibrary_tags, 0) AS openlibrary_tags
FROM catalogue c
LEFT JOIN blurb b ON b.work = c.work
LEFT JOIN tags t ON t.work = c.work
LEFT JOIN counts n ON n.work = c.work;
