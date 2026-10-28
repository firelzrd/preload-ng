-- Keep the prediction model's state in one model-independent table.
--
-- There used to be a Markov-only `markovs` table, which left no place for the
-- state of any other model. The model decides the shape of a row; this table
-- only stores it.
--
-- `values_json` is a JSON array of numbers. It is not a BLOB so that the
-- contents can be read when the database is opened with `sqlite3` (`markovs`
-- held rkyv BLOBs, unreadable when opened). What the positions mean is known
-- only to the model, so rows are matched by `version`; rows of a different
-- version are discarded on load.
--
-- `key_b` is the empty string for models with a single key. It is not NULL
-- because SQLite's UNIQUE index treats NULLs as distinct from each other, so
-- the primary key could no longer prevent duplicates.
CREATE TABLE IF NOT EXISTS model_state (
    model_name  TEXT NOT NULL,
    version     INTEGER NOT NULL,
    key_a       TEXT NOT NULL,
    key_b       TEXT NOT NULL,
    values_json TEXT NOT NULL,
    PRIMARY KEY (model_name, key_a, key_b)
);

DROP TABLE IF EXISTS markovs;

-- `prob` was always written as 1.0, and on reading it back `ExeMapIndex` had
-- nowhere to keep it, so it was dropped. Weights belong to the model, so they
-- are expressed in `model_state`.
ALTER TABLE exe_maps DROP COLUMN prob;
