-- L0: the belief texts, verbatim. The only table that can't be rebuilt.
CREATE TABLE IF NOT EXISTS log (
  seq bigint GENERATED ALWAYS AS IDENTITY,
  id text PRIMARY KEY,
  md text NOT NULL,
  stored_at timestamptz NOT NULL DEFAULT now()
);
CREATE OR REPLACE FUNCTION log_is_append_only() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
  RAISE EXCEPTION 'beliefs are append-only: supersede or retract, never edit or delete';
END $$;
CREATE OR REPLACE TRIGGER append_only BEFORE UPDATE OR DELETE OR TRUNCATE ON log
  FOR EACH STATEMENT EXECUTE FUNCTION log_is_append_only();

-- Everything below is derived from `log` (or, for vectors, from the embedding model).
CREATE TABLE IF NOT EXISTS beliefs (
  id text PRIMARY KEY,
  slug text NOT NULL,
  claim text NOT NULL,
  scope text NOT NULL,
  also_in text[] NOT NULL,
  txn_time text COLLATE "C" NOT NULL,
  content boolean NOT NULL,        -- a proposition, not an edge-belief
  branch_only boolean NOT NULL,    -- generality: branch
  audience smallint NOT NULL,      -- Aspects::audience_rank
  terms integer NOT NULL           -- token count, for BM25
);
CREATE INDEX IF NOT EXISTS beliefs_slug ON beliefs (slug);
CREATE INDEX IF NOT EXISTS beliefs_scope ON beliefs (scope) WHERE content;

-- One row per edge, reified (carrier = the edge-belief) or inline (carrier = subject).
CREATE TABLE IF NOT EXISTS edges (
  carrier text NOT NULL,
  subject text NOT NULL,
  object text NOT NULL,
  kind text NOT NULL,
  semantic text NOT NULL           -- defeat | justify | collapse | annotate
);
CREATE INDEX IF NOT EXISTS edges_carrier ON edges (carrier);
CREATE INDEX IF NOT EXISTS edges_subject ON edges (subject);
CREATE INDEX IF NOT EXISTS edges_object ON edges (object);

-- BM25 postings, cut by memory_core::keyword::tokens so identifiers split as they do in memory.
CREATE TABLE IF NOT EXISTS terms (
  term text NOT NULL,
  belief text NOT NULL,
  tf integer NOT NULL,
  PRIMARY KEY (term, belief)
);

CREATE TABLE IF NOT EXISTS embeddings (
  model text NOT NULL,
  belief text NOT NULL,
  vec halfvec NOT NULL,
  PRIMARY KEY (model, belief)
);
-- Half precision: three vectors of 1,024 numbers to a page instead of one, and a question compared with 2,500 of
-- them in 1.5 ms instead of 7. Outside the row (the default for this size) it would be 15.
DO $$ BEGIN
  IF (SELECT format_type(atttypid, NULL) <> 'halfvec' FROM pg_attribute WHERE attrelid = 'embeddings'::regclass AND attname = 'vec') THEN
    ALTER TABLE embeddings ALTER COLUMN vec TYPE halfvec USING vec::halfvec;
  END IF;
END $$;
ALTER TABLE embeddings ALTER COLUMN vec SET STORAGE PLAIN;

-- Everything below is a hosted server's working state, not memory.

-- What a caller asked to have saved, from the moment it was accepted. `req` is the call as it came;
-- `result` is what became of it.
CREATE TABLE IF NOT EXISTS saves (
  id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
  key text NOT NULL,               -- the same claim, evidence and place: the same key
  req jsonb NOT NULL,
  at timestamptz NOT NULL DEFAULT now(),
  state text NOT NULL DEFAULT 'checking', -- checking | filed | split | returned | resaved | refused
  result jsonb NOT NULL DEFAULT '{}'
);
CREATE INDEX IF NOT EXISTS saves_key ON saves (key, id);

-- Work to do. Whoever sets `leased` has the job until then; a server that dies just lets it lapse.
CREATE TABLE IF NOT EXISTS jobs (
  id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
  kind text NOT NULL,
  ref text NOT NULL,
  due timestamptz NOT NULL DEFAULT now(),
  leased timestamptz,
  tries integer NOT NULL DEFAULT 0,
  error text,
  made timestamptz NOT NULL DEFAULT now(),
  UNIQUE (kind, ref)
);
CREATE INDEX IF NOT EXISTS jobs_due ON jobs (kind, due);

-- What the files beside a store hold (`side.rs`), under the same names: texts that change...
CREATE TABLE IF NOT EXISTS notes (
  name text PRIMARY KEY,           -- 'worlds.json', '.oauth.json', or one per thing: 'recall/r12ab34'
  body text NOT NULL,
  at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS notes_at ON notes (at);
-- ...and logs that only grow.
CREATE TABLE IF NOT EXISTS lines (
  id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
  log text NOT NULL,
  body text NOT NULL,
  at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS lines_log ON lines (log, id);
CREATE INDEX IF NOT EXISTS lines_at ON lines (log, at);
