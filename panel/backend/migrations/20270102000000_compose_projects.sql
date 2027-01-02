-- A Docker Compose project that already exists in a folder on a server, which the
-- panel moves to a new image version by changing one variable in its `.env`.
-- Deleting the row forgets the project; the folder and containers are not ours.
CREATE TABLE IF NOT EXISTS compose_projects (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    user_id UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    server_id UUID NOT NULL REFERENCES servers(id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    directory TEXT NOT NULL,
    -- The variable in `<directory>/.env` that holds the version.
    env_var TEXT NOT NULL,
    -- The Compose service whose health decides whether a deploy succeeded.
    service TEXT NOT NULL,
    -- Removed from a git tag to get the version.
    tag_prefix TEXT NOT NULL DEFAULT 'v',
    health_timeout_secs INTEGER NOT NULL DEFAULT 120,
    current_version TEXT,
    status TEXT NOT NULL DEFAULT 'idle',
    last_deployed_at TIMESTAMPTZ,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);
CREATE UNIQUE INDEX IF NOT EXISTS idx_compose_projects_server_name ON compose_projects (server_id, name);
CREATE INDEX IF NOT EXISTS idx_compose_projects_user_id ON compose_projects (user_id);

CREATE TABLE IF NOT EXISTS compose_project_deploys (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    compose_project_id UUID NOT NULL REFERENCES compose_projects(id) ON DELETE CASCADE,
    version TEXT NOT NULL,
    previous_version TEXT,
    status TEXT NOT NULL DEFAULT 'running',
    rolled_back BOOLEAN NOT NULL DEFAULT FALSE,
    error TEXT,
    steps JSONB NOT NULL DEFAULT '[]',
    triggered_by TEXT NOT NULL,
    details TEXT,
    -- The caller's `Idempotency-Key`, so a retry finds the deploy it started.
    idempotency_key TEXT,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    finished_at TIMESTAMPTZ
);
CREATE INDEX IF NOT EXISTS idx_compose_project_deploys_project
    ON compose_project_deploys (compose_project_id, created_at DESC);
-- One deploy of a project at a time, whatever the code above it does.
CREATE UNIQUE INDEX IF NOT EXISTS idx_compose_project_deploys_running
    ON compose_project_deploys (compose_project_id) WHERE status = 'running';
CREATE UNIQUE INDEX IF NOT EXISTS idx_compose_project_deploys_idempotency_key
    ON compose_project_deploys (compose_project_id, idempotency_key) WHERE idempotency_key IS NOT NULL;

-- Same policy as git_deploy_oidc_trusts. The ref is required here: the version
-- is read from the tag, so only tags can be trusted. Spent tokens are shared with
-- git deployments, in git_deploy_oidc_spent_tokens.
CREATE TABLE IF NOT EXISTS compose_project_oidc_trusts (
    compose_project_id UUID PRIMARY KEY REFERENCES compose_projects(id) ON DELETE CASCADE,
    repository TEXT NOT NULL,
    repository_id TEXT,
    ref_pattern TEXT NOT NULL,
    environment TEXT,
    audience TEXT NOT NULL,
    enabled BOOLEAN NOT NULL DEFAULT TRUE,
    last_used_at TIMESTAMPTZ,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);
