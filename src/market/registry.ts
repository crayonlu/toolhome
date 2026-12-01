import { AppError } from '../domain/errors.js';

/** Default endpoint of the official MCP Registry API (v0). */
export const DEFAULT_REGISTRY_URL = 'https://registry.modelcontextprotocol.io/v0';

/**
 * A transport exactly as the registry states it. `type` and `url` are copied
 * verbatim; every other field survives untouched in `details`.
 */
export interface RegistryTransport {
  type: string;
  url: string | null;
  details: Record<string, unknown>;
}

export interface RegistryPackage {
  /** Registry package registry type (`npm`, `pypi`, `oci`, ...), verbatim. */
  registryType: string;
  /** Package identifier, verbatim. */
  identifier: string;
  /** Version stated for this package, or null when the registry omits it. */
  version: string | null;
  runtimeHint: string | null;
  transport: RegistryTransport | null;
  details: Record<string, unknown>;
}

/**
 * A registry record normalized for preview. Strings are never rewritten: the
 * Market surface must show exactly what the registry published. Anything the
 * registry leaves absent or contradictory becomes an entry in `uncertainties`
 * instead of a guessed value.
 */
export interface RegistryEntry {
  source: 'registry';
  /** Base URL or exact request URL the record came from, for audit. */
  registryUrl: string;
  name: string;
  title: string | null;
  description: string;
  version: string | null;
  websiteUrl: string | null;
  repositoryUrl: string | null;
  packages: RegistryPackage[];
  remotes: RegistryTransport[];
  /** Objective statements about absent or contradictory registry data. */
  uncertainties: string[];
}

export interface RegistrySearchResult {
  registryUrl: string;
  count: number;
  entries: RegistryEntry[];
}

export interface RegistryClientOptions {
  baseUrl?: string;
  fetch?: typeof fetch;
  timeoutMs?: number;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value);
}

function verbatimString(value: unknown): string | null {
  // No trim, no case folding: the registry's own wording is the contract.
  return typeof value === 'string' && value.length > 0 ? value : null;
}

function parseTransport(value: unknown): RegistryTransport | null {
  if (!isRecord(value)) return null;
  const type = verbatimString(value.type);
  if (type === null) return null;
  const { type: _type, url: _url, ...details } = value;
  return { type, url: verbatimString(value.url), details };
}

function parsePackage(value: unknown): RegistryPackage | null {
  if (!isRecord(value)) return null;
  const registryType = verbatimString(value.registryType);
  const identifier = verbatimString(value.identifier);
  if (registryType === null || identifier === null) return null;
  const { registryType: _registryType, identifier: _identifier, ...details } = value;
  return {
    registryType,
    identifier,
    version: verbatimString(value.version),
    runtimeHint: verbatimString(value.runtimeHint),
    transport: parseTransport(value.transport),
    details,
  };
}

/**
 * Normalizes one registry record (either the `{ server, _meta }` wrapper or a
 * bare server object) without inventing data. Throws only when the record has
 * no usable name, because a nameless preview cannot be trusted or referenced.
 */
export function normalizeRegistryRecord(record: unknown, registryUrl: string): RegistryEntry {
  if (!isRecord(record)) {
    throw new AppError('invalid_registry_record', 'Registry record is not an object', 502);
  }
  const server = isRecord(record.server) ? record.server : record;
  const name = verbatimString(server.name);
  if (name === null) {
    throw new AppError('invalid_registry_record', 'Registry record has no server name', 502);
  }

  const uncertainties: string[] = [];
  const description = verbatimString(server.description);
  if (description === null) {
    uncertainties.push('The registry record does not include a description.');
  }
  const version = verbatimString(server.version);
  if (version === null) {
    uncertainties.push('The registry record does not state a version.');
  }

  const packages = Array.isArray(server.packages)
    ? server.packages
        .map((item) => parsePackage(item))
        .filter((item): item is RegistryPackage => item !== null)
    : [];
  const remotes = Array.isArray(server.remotes)
    ? server.remotes
        .map((item) => parseTransport(item))
        .filter((item): item is RegistryTransport => item !== null)
    : [];

  if (packages.length === 0 && remotes.length === 0) {
    uncertainties.push(
      'The registry record lists neither a package nor a remote endpoint, so ToolHome cannot say how to run it.',
    );
  }
  if (remotes.length > 1) {
    uncertainties.push(
      `The registry record lists ${remotes.length} remote endpoints; choose one deliberately.`,
    );
  }
  if (remotes.length > 0 && packages.length > 0) {
    uncertainties.push(
      'The registry record lists both packages and remote endpoints; choose one deliberately.',
    );
  }

  const repository = isRecord(server.repository) ? server.repository : null;

  return {
    source: 'registry',
    registryUrl,
    name,
    title: verbatimString(server.title),
    description: description ?? '',
    version,
    websiteUrl: verbatimString(server.websiteUrl),
    repositoryUrl: repository === null ? null : verbatimString(repository.url),
    packages,
    remotes,
    uncertainties,
  };
}

function recordVersion(record: unknown): string | null {
  if (!isRecord(record) || !isRecord(record.server)) return null;
  return verbatimString(record.server.version);
}

function officialMeta(record: unknown): Record<string, unknown> | null {
  if (!isRecord(record) || !isRecord(record._meta)) return null;
  const meta = record._meta['io.modelcontextprotocol.registry/official'];
  return isRecord(meta) ? meta : null;
}

/** Numeric dotted comparison with a lexical tie-break; good enough for versions. */
function compareVersions(left: string, right: string): number {
  const parse = (value: string): (number | string)[] =>
    value.split(/[.+-]/).map((part) => (/^\d+$/.test(part) ? Number(part) : part));
  const a = parse(left);
  const b = parse(right);
  for (let index = 0; index < Math.max(a.length, b.length); index += 1) {
    const one = a[index];
    const two = b[index];
    if (one === undefined) return -1;
    if (two === undefined) return 1;
    if (one === two) continue;
    if (typeof one === 'number' && typeof two === 'number') return one - two;
    return String(one).localeCompare(String(two));
  }
  return 0;
}

/** Picks the version the registry marks `isLatest`, else the highest version. */
function pickLatestVersion(records: unknown[]): unknown {
  const flagged = records.filter((record) => officialMeta(record)?.isLatest === true);
  const pool = flagged.length > 0 ? flagged : records;
  return [...pool].sort((left, right) => {
    const leftVersion = recordVersion(left);
    const rightVersion = recordVersion(right);
    if (leftVersion === null || rightVersion === null) return 0;
    return compareVersions(rightVersion, leftVersion);
  })[0];
}

/**
 * Read-only client for the official MCP Registry. It never installs, writes or
 * mutates catalog state: search and preview only return normalized records.
 */
export class RegistryClient {
  readonly #baseUrl: string;
  readonly #fetch: typeof fetch;
  readonly #timeoutMs: number;

  constructor(options: RegistryClientOptions = {}) {
    this.#baseUrl = (options.baseUrl ?? DEFAULT_REGISTRY_URL).replace(/\/+$/, '');
    this.#fetch = options.fetch ?? fetch;
    this.#timeoutMs = options.timeoutMs ?? 15_000;
  }

  get baseUrl(): string {
    return this.#baseUrl;
  }

  async search(query: string, limit = 20): Promise<RegistrySearchResult> {
    const url = new URL(`${this.#baseUrl}/servers`);
    if (query !== '') url.searchParams.set('search', query);
    url.searchParams.set('limit', String(Math.min(Math.max(Math.trunc(limit), 1), 100)));
    const body = await this.#request(url);
    if (!Array.isArray(body.servers)) {
      throw new AppError(
        'invalid_registry_response',
        'The registry response has no servers array',
        502,
      );
    }
    const entries = body.servers.map((record) => normalizeRegistryRecord(record, url.toString()));
    return { registryUrl: url.toString(), count: entries.length, entries };
  }

  async get(name: string): Promise<RegistryEntry> {
    if (name === '') {
      throw new AppError('invalid_input', 'A registry server name is required', 400);
    }
    // The registry has no bare single-record route: GET /servers/<name> is 404.
    // Versions live under /versions and the body is a server array, so pick the
    // record the registry marks latest (falling back to the highest version).
    const url = new URL(`${this.#baseUrl}/servers/${encodeURIComponent(name)}/versions`);
    const body = await this.#request(url);
    if (!Array.isArray(body.servers) || body.servers.length === 0) {
      throw new AppError(
        'registry_not_found',
        `The official MCP Registry has no versions for "${name}"`,
        404,
      );
    }
    return normalizeRegistryRecord(pickLatestVersion(body.servers), url.toString());
  }

  async #request(url: URL): Promise<Record<string, unknown>> {
    let response: Response;
    try {
      response = await this.#fetch(url, {
        headers: { accept: 'application/json' },
        signal: AbortSignal.timeout(this.#timeoutMs),
      });
    } catch (error) {
      throw new AppError(
        'registry_unreachable',
        `Official MCP Registry is unreachable: ${error instanceof Error ? error.message : String(error)}`,
        502,
      );
    }
    if (!response.ok) {
      throw new AppError(
        'registry_error',
        `Official MCP Registry returned HTTP ${response.status}`,
        502,
      );
    }
    let body: unknown;
    try {
      body = await response.json();
    } catch {
      throw new AppError('invalid_registry_response', 'The registry response is not JSON', 502);
    }
    if (!isRecord(body)) {
      throw new AppError(
        'invalid_registry_response',
        'The registry response is not an object',
        502,
      );
    }
    return body;
  }
}
