//! The schema, statement for statement the one the TypeScript server creates.
//! `IF NOT EXISTS` everywhere makes this safe to run on every boot and on a
//! database written by either implementation.

pub const STATEMENTS: &[&str] = &[
    "CREATE TABLE IF NOT EXISTS servers (
        id TEXT PRIMARY KEY,
        slug TEXT NOT NULL UNIQUE,
        name TEXT NOT NULL,
        kind TEXT NOT NULL CHECK (kind IN ('remote', 'home', 'node')),
        node_id TEXT,
        transport_json TEXT NOT NULL,
        credential_id TEXT REFERENCES credentials(id) ON DELETE SET NULL,
        enabled INTEGER NOT NULL,
        settings_json TEXT NOT NULL,
        created_at TEXT NOT NULL,
        updated_at TEXT NOT NULL
      )",
    "CREATE TABLE IF NOT EXISTS credentials (
        id TEXT PRIMARY KEY,
        name TEXT NOT NULL,
        type TEXT NOT NULL,
        encrypted_payload TEXT NOT NULL,
        status TEXT NOT NULL,
        expires_at TEXT,
        created_at TEXT NOT NULL,
        updated_at TEXT NOT NULL
      )",
    "CREATE TABLE IF NOT EXISTS api_keys (
        id TEXT PRIMARY KEY,
        kind TEXT NOT NULL CHECK (kind IN ('control', 'access')),
        name TEXT NOT NULL,
        prefix TEXT NOT NULL,
        digest TEXT NOT NULL UNIQUE,
        scope TEXT DEFAULT 'admin' CHECK (scope IN ('admin', 'agent')),
        created_at TEXT NOT NULL,
        last_used_at TEXT,
        revoked_at TEXT
      )",
    "CREATE TABLE IF NOT EXISTS capability_snapshots (
        server_id TEXT PRIMARY KEY REFERENCES servers(id) ON DELETE CASCADE,
        version INTEGER NOT NULL,
        protocol_version TEXT NOT NULL,
        protocol_era TEXT NOT NULL,
        server_info_json TEXT,
        capabilities_json TEXT NOT NULL,
        instructions TEXT,
        tools_json TEXT NOT NULL,
        resources_json TEXT NOT NULL,
        resource_templates_json TEXT NOT NULL,
        prompts_json TEXT NOT NULL,
        tools_result_json TEXT NOT NULL,
        resources_result_json TEXT NOT NULL,
        resource_templates_result_json TEXT NOT NULL,
        prompts_result_json TEXT NOT NULL,
        fingerprint TEXT NOT NULL,
        refreshed_at TEXT NOT NULL
      )",
    "CREATE TABLE IF NOT EXISTS runtime_states (
        server_id TEXT PRIMARY KEY REFERENCES servers(id) ON DELETE CASCADE,
        status TEXT NOT NULL,
        protocol_version TEXT,
        protocol_era TEXT,
        process_id INTEGER,
        restart_count INTEGER NOT NULL,
        last_success_at TEXT,
        last_error TEXT,
        updated_at TEXT NOT NULL
      )",
    "CREATE TABLE IF NOT EXISTS node_reports (
        server_id TEXT PRIMARY KEY REFERENCES servers(id) ON DELETE CASCADE,
        node_id TEXT NOT NULL,
        status TEXT NOT NULL,
        last_error TEXT,
        probe_ok INTEGER,
        probe_detail TEXT,
        tools INTEGER,
        reported_at TEXT NOT NULL
      )",
    "CREATE INDEX IF NOT EXISTS idx_node_reports_node ON node_reports(node_id)",
    "CREATE TABLE IF NOT EXISTS events (
        id TEXT PRIMARY KEY,
        level TEXT NOT NULL,
        type TEXT NOT NULL,
        server_id TEXT REFERENCES servers(id) ON DELETE SET NULL,
        message TEXT NOT NULL,
        detail_json TEXT NOT NULL,
        created_at TEXT NOT NULL
      )",
    "CREATE TABLE IF NOT EXISTS metadata (
        metadata_key TEXT PRIMARY KEY,
        metadata_value TEXT NOT NULL
      )",
    "CREATE INDEX IF NOT EXISTS idx_events_created_at ON events(created_at DESC)",
    "CREATE INDEX IF NOT EXISTS idx_events_server_id ON events(server_id, created_at DESC)",
    "CREATE TRIGGER IF NOT EXISTS trim_old_events
      AFTER INSERT ON events
      WHEN (SELECT COUNT(*) FROM events) > 10100
      BEGIN
        DELETE FROM events
        WHERE id IN (
          SELECT id FROM events ORDER BY created_at DESC LIMIT -1 OFFSET 10000
        );
      END",
    "CREATE TABLE IF NOT EXISTS server_projections (
        server_id TEXT PRIMARY KEY REFERENCES servers(id) ON DELETE CASCADE,
        default_visibility TEXT NOT NULL CHECK (default_visibility IN ('visible', 'hidden')),
        updated_at TEXT NOT NULL
      )",
    "CREATE TABLE IF NOT EXISTS tool_projections (
        server_id TEXT NOT NULL REFERENCES servers(id) ON DELETE CASCADE,
        upstream_tool_name TEXT NOT NULL,
        visibility TEXT NOT NULL CHECK (visibility IN ('inherit', 'visible', 'hidden')),
        updated_at TEXT NOT NULL,
        PRIMARY KEY (server_id, upstream_tool_name)
      )",
    "CREATE TABLE IF NOT EXISTS tool_calls (
        id TEXT PRIMARY KEY,
        endpoint_type TEXT NOT NULL CHECK (endpoint_type IN ('aggregate', 'individual', 'management', 'cli')),
        principal_kind TEXT NOT NULL,
        principal_id TEXT NOT NULL,
        server_id TEXT REFERENCES servers(id) ON DELETE SET NULL,
        exposed_tool_name TEXT NOT NULL,
        upstream_tool_name TEXT NOT NULL,
        status TEXT NOT NULL,
        error_type TEXT,
        started_at TEXT NOT NULL,
        completed_at TEXT NOT NULL,
        duration_ms INTEGER NOT NULL
      )",
    "CREATE INDEX IF NOT EXISTS idx_tool_calls_started ON tool_calls(started_at DESC)",
    "CREATE INDEX IF NOT EXISTS idx_tool_calls_server ON tool_calls(server_id, started_at DESC)",
    "CREATE INDEX IF NOT EXISTS idx_tool_calls_principal ON tool_calls(principal_id, started_at DESC)",
    "CREATE INDEX IF NOT EXISTS idx_tool_calls_tool ON tool_calls(upstream_tool_name, started_at DESC)",
    "CREATE TRIGGER IF NOT EXISTS trim_tool_calls
      AFTER INSERT ON tool_calls
      WHEN (SELECT COUNT(*) FROM tool_calls) > 200000
      BEGIN
        DELETE FROM tool_calls
        WHERE id IN (
          SELECT id FROM tool_calls ORDER BY started_at DESC LIMIT -1 OFFSET 200000
        );
      END",
    "CREATE TABLE IF NOT EXISTS market_installations (
        id TEXT PRIMARY KEY,
        source TEXT NOT NULL CHECK (source IN ('curated', 'registry')),
        entry_id TEXT NOT NULL,
        entry_version TEXT NOT NULL,
        recipe_revision TEXT NOT NULL,
        target_type TEXT NOT NULL CHECK (target_type IN ('server', 'cli')),
        target_id TEXT NOT NULL,
        credential_id TEXT REFERENCES credentials(id) ON DELETE SET NULL,
        installed_at TEXT NOT NULL
      )",
    "CREATE INDEX IF NOT EXISTS idx_installations_entry ON market_installations(entry_id)",
    "CREATE TABLE IF NOT EXISTS install_jobs (
        id TEXT PRIMARY KEY,
        entry_id TEXT NOT NULL,
        requested_version TEXT,
        idempotency_key TEXT NOT NULL UNIQUE,
        status TEXT NOT NULL CHECK (status IN ('awaiting_secret', 'installing', 'updating', 'completed', 'failed', 'interrupted')),
        step TEXT NOT NULL,
        bounded_output TEXT NOT NULL,
        result_reference TEXT,
        action_id TEXT,
        error_code TEXT,
        created_at TEXT NOT NULL,
        updated_at TEXT NOT NULL
      )",
    "CREATE INDEX IF NOT EXISTS idx_install_jobs_status ON install_jobs(status, updated_at)",
    "CREATE TABLE IF NOT EXISTS secure_actions (
        id TEXT PRIMARY KEY,
        kind TEXT NOT NULL,
        target TEXT NOT NULL,
        principal_id TEXT NOT NULL,
        status TEXT NOT NULL CHECK (status IN ('pending', 'completed', 'expired')),
        values_json TEXT NOT NULL DEFAULT '{}',
        expires_at TEXT NOT NULL,
        created_at TEXT NOT NULL,
        completed_at TEXT
      )",
    "CREATE INDEX IF NOT EXISTS idx_secure_actions_principal ON secure_actions(principal_id)",
    "CREATE TABLE IF NOT EXISTS clis (
        id TEXT PRIMARY KEY,
        slug TEXT NOT NULL UNIQUE,
        name TEXT NOT NULL,
        command TEXT NOT NULL,
        execution_mode TEXT NOT NULL CHECK (execution_mode IN ('host', 'docker')),
        entrypoint TEXT,
        auth_strategy TEXT NOT NULL DEFAULT 'none',
        container_volumes_json TEXT NOT NULL DEFAULT '[]',
        platform TEXT,
        allow_list_json TEXT NOT NULL,
        credential_bindings_json TEXT NOT NULL DEFAULT '{}',
        interactive INTEGER NOT NULL,
        credential_id TEXT REFERENCES credentials(id) ON DELETE SET NULL,
        probe_json TEXT,
        enabled INTEGER NOT NULL,
        timeout_ms INTEGER NOT NULL,
        max_output_bytes INTEGER NOT NULL,
        created_at TEXT NOT NULL,
        updated_at TEXT NOT NULL
      )",
    "CREATE INDEX IF NOT EXISTS idx_clis_slug ON clis(slug)",
];
