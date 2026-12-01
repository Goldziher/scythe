CREATE TABLE probe_items (
    id TEXT PRIMARY KEY,
    qty INT NOT NULL,
    label TEXT NOT NULL,
    tags TEXT[] NOT NULL DEFAULT '{}',
    doc JSONB NOT NULL DEFAULT '{}',
    due_on DATE,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE probe_threads (
    "createdAt" TIMESTAMPTZ NOT NULL DEFAULT now(),
    "ownerId" TEXT NOT NULL
);
