-- Stage amazon (07-engine-v2.md §1, §4): Amazon Reviews 2023, Books and Kindle_Store (McAuley
-- Lab). The items' metadata, each item's Open Library work, and every star rating with its
-- reader and time: a reader sign for catalogue admission now, reader histories for the scorer's
-- training later. Review text is never read (Revision 2).
-- Variables: az_meta_books, az_meta_kindle, az_books, az_kindle (the downloaded files).

-- Fields read as JSON where the dump's types vary from record to record.
CREATE OR REPLACE MACRO az_meta(path, store) AS TABLE
    SELECT store AS store, parent_asin AS asin, nullif(trim(title), '') AS title,
           -- Print items often name the author only in 'store': 'Peter Ackroyd (Author)'.
           coalesce(nullif(trim(author ->> '$.name'), ''), nullif(trim(regexp_extract(store, '^(.+?) \(Author\)', 1)), '')) AS author,
           -- Kindle items keep the blurb in features; print items in description, after
           -- headings such as 'Review' and 'About the Author'. The longer of the two.
           CASE WHEN length(array_to_string(coalesce(features, []), ' ')) >= length(array_to_string(coalesce(description, []), ' '))
                THEN nullif(trim(array_to_string(coalesce(features, []), ' ')), '')
                ELSE nullif(trim(array_to_string(coalesce(description, []), ' ')), '') END AS blurb,
           list_filter(coalesce(categories, []), lambda c: c NOT IN ('Books', 'Kindle Store', 'Kindle eBooks')) AS categories,
           coalesce(TRY_CAST(rating_number AS BIGINT), 0) AS rating_number,
           TRY_CAST(average_rating AS DOUBLE) AS average_rating,
           coalesce(isbn13(details ->> '$."ISBN 13"'), isbn13(details ->> '$."ISBN 10"'),
                    CASE WHEN regexp_full_match(parent_asin, '[0-9]{9}[0-9X]') THEN isbn13(parent_asin) END) AS isbn13,
           year_of(coalesce(details ->> '$."Publication date"', details ->> '$.Publisher')) AS year
    FROM read_json(path, format = 'newline_delimited', compression = 'gzip',
                   columns = {'parent_asin': 'VARCHAR', 'title': 'VARCHAR', 'author': 'JSON', 'store': 'VARCHAR',
                              'features': 'VARCHAR[]', 'description': 'VARCHAR[]', 'categories': 'VARCHAR[]',
                              'rating_number': 'JSON', 'average_rating': 'JSON', 'details': 'JSON'})
    WHERE parent_asin IS NOT NULL;

-- One row per item; an item in both files (rare) keeps its Books record.
CREATE OR REPLACE TABLE amazon_items AS
SELECT row_number() OVER (ORDER BY asin)::INTEGER AS item, *
FROM (
    SELECT * FROM az_meta(getvariable('az_meta_books'), 'books')
    UNION ALL
    SELECT * FROM az_meta(getvariable('az_meta_kindle'), 'kindle')
    QUALIFY row_number() OVER (PARTITION BY asin ORDER BY store) = 1
);

-- Ratings: the review's stars and time only. A reader is the dump's user_id, the same across
-- both files; one row per (reader, item), the latest rating.
CREATE OR REPLACE MACRO az_reviews(path) AS TABLE
    SELECT user_id, parent_asin AS asin, TRY_CAST(rating AS INTEGER) AS rating,
           make_timestamp(TRY_CAST(timestamp AS BIGINT) * 1000) AS at
    FROM read_json(path, format = 'newline_delimited', compression = 'gzip',
                   columns = {'user_id': 'VARCHAR', 'parent_asin': 'VARCHAR', 'rating': 'DOUBLE', 'timestamp': 'BIGINT'})
    WHERE user_id IS NOT NULL AND parent_asin IS NOT NULL AND rating BETWEEN 1 AND 5;

CREATE OR REPLACE TABLE az_rated AS
SELECT * FROM az_reviews(getvariable('az_books'))
UNION ALL
SELECT * FROM az_reviews(getvariable('az_kindle'));

CREATE OR REPLACE TABLE amazon_users AS
SELECT user_id, (row_number() OVER (ORDER BY user_id))::INTEGER AS user
FROM (SELECT DISTINCT user_id FROM az_rated);

CREATE OR REPLACE TABLE amazon_ratings AS
SELECT u.user, i.item, arg_max(r.rating, r.at)::TINYINT AS rating, max(r.at) AS at
FROM az_rated r
JOIN amazon_users u ON u.user_id = r.user_id
JOIN amazon_items i ON i.asin = r.asin
GROUP BY u.user, i.item;

DROP TABLE az_rated;

-- Each item's Open Library work: by ISBN (the item's, or its ASIN when that is an ISBN-10),
-- else by ASIN through the editions' Amazon ids, else by normalised title and an author's name.
-- Within one way, the work with the most matching editions (ties: the smaller key).
CREATE OR REPLACE TABLE amazon_work_map AS
WITH by_isbn AS (
    SELECT i.item, e.work, count(*) AS n
    FROM amazon_items i
    JOIN (SELECT unnest(isbns) AS isbn, work FROM ol_editions WHERE work IS NOT NULL) e ON e.isbn = i.isbn13
    GROUP BY ALL
),
by_asin AS (
    SELECT i.item, e.work, count(*) AS n
    FROM amazon_items i
    JOIN (SELECT unnest(asins) AS asin, work FROM ol_editions WHERE work IS NOT NULL AND len(asins) > 0) e ON e.asin = i.asin
    WHERE i.item NOT IN (SELECT item FROM by_isbn)
    GROUP BY ALL
),
unmatched AS (
    SELECT item, title_norm(title) AS t, name_norm(author) AS a
    FROM amazon_items
    WHERE item NOT IN (SELECT item FROM by_isbn) AND item NOT IN (SELECT item FROM by_asin)
      AND title IS NOT NULL AND author IS NOT NULL AND title_norm(title) <> '' AND name_norm(author) <> ''
),
ol_titled AS (
    SELECT w.work, title_norm(w.title) AS t, w.authors
    FROM ol_works w
    WHERE w.title IS NOT NULL AND title_norm(w.title) IN (SELECT t FROM unmatched)
),
ol_named AS (
    SELECT o.work, o.t, name_norm(n.name) AS a
    FROM (SELECT work, t, unnest(authors) AS author FROM ol_titled) o
    JOIN ol_authors n ON n.author = o.author
    WHERE n.name IS NOT NULL
),
editions AS (
    SELECT work, count(*) AS n FROM ol_editions WHERE work IN (SELECT work FROM ol_named) GROUP BY work
),
by_title AS (
    SELECT u.item, o.work, coalesce(e.n, 0) AS n
    FROM unmatched u
    JOIN ol_named o ON o.t = u.t AND o.a = u.a
    LEFT JOIN editions e ON e.work = o.work
),
ways AS (
    SELECT item, work, n, 1 AS way FROM by_isbn
    UNION ALL SELECT item, work, n, 2 FROM by_asin
    UNION ALL SELECT item, work, n, 3 FROM by_title
)
SELECT item, coalesce(r.new, w.work) AS work, CASE way WHEN 1 THEN 'isbn' WHEN 2 THEN 'asin' ELSE 'title' END AS how
FROM ways w LEFT JOIN ol_redirects r ON r.old = w.work
QUALIFY row_number() OVER (PARTITION BY item ORDER BY way, n DESC, w.work) = 1;

-- Amazon numbers per Open Library work: ratings in the dump (n, sum) and the store's own rating
-- count (rating_number, which also counts ratings without a review).
CREATE OR REPLACE TABLE amazon_per_work AS
WITH rated AS (
    SELECT item, count(*) AS n, sum(rating) AS s FROM amazon_ratings GROUP BY item
)
SELECT m.work, coalesce(sum(r.n), 0)::BIGINT AS az_n, coalesce(sum(r.s), 0)::BIGINT AS az_sum,
       sum(i.rating_number)::BIGINT AS az_rating_number, count(*)::INTEGER AS az_items, min(i.year) AS az_year
FROM amazon_work_map m
JOIN amazon_items i ON i.item = m.item
LEFT JOIN rated r ON r.item = m.item
GROUP BY m.work;
