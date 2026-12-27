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
  vec vector NOT NULL,
  PRIMARY KEY (model, belief)
);
ALTER TABLE embeddings ALTER COLUMN vec SET STORAGE PLAIN;
