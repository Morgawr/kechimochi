/**
 * Cloud-sync e2e support backed by the Firebase Emulator Suite.
 *
 * The app under test talks to the Auth and Firestore emulators exactly as it
 * talks to production (see src-tauri/src/sync_firebase.rs). These helpers play
 * the part of "another device" on the same account: they read and write the
 * account's manifests and chunked snapshot objects directly through the
 * emulator's REST API, bypassing security rules with the emulator-only
 * `Bearer owner` token.
 *
 * Start the emulators before the e2e run:
 *   firebase emulators:start --project demo-kechimochi --only auth,firestore
 * (scripts/e2e-desktop-docker.sh does this inside the container).
 */

import { createHash, randomUUID } from 'node:crypto';
import { gunzipSync, gzipSync } from 'node:zlib';

export const FIREBASE_E2E_PROJECT_ID = 'demo-kechimochi';
// `firebase emulators:exec` exports the standard variables for the ports it used.
const AUTH_HOST = process.env.E2E_FIREBASE_AUTH_EMULATOR_HOST
    || process.env.FIREBASE_AUTH_EMULATOR_HOST
    || '127.0.0.1:9099';
const FIRESTORE_HOST = process.env.E2E_FIRESTORE_EMULATOR_HOST
    || process.env.FIRESTORE_EMULATOR_HOST
    || '127.0.0.1:8080';
const ADMIN_HEADERS = { Authorization: 'Bearer owner', 'Content-Type': 'application/json' };
const DOCUMENTS_ROOT = `http://${FIRESTORE_HOST}/v1/projects/${FIREBASE_E2E_PROJECT_ID}/databases/(default)/documents`;
const DOCUMENT_NAME_ROOT = `projects/${FIREBASE_E2E_PROJECT_ID}/databases/(default)/documents`;
/** Must match CHUNK_BYTES in sync_firebase.rs. */
const CHUNK_BYTES = 768 * 1024;
const REMOTE_DEVICE_ID = 'remote-e2e-device';

type JsonObject = Record<string, unknown>;

export type RemoteManifest = {
    sync_protocol_version: number;
    db_schema_version: number;
    profile_id: string;
    profile_name: string;
    snapshot_id: string;
    snapshot_sha256: string;
    remote_generation: number;
    updated_at: string;
    last_writer_device_id: string;
};

export type SnapshotMedia = JsonObject & {
    uid: string;
    title: string;
    variant: string;
    description: string;
    extra_data: string;
    updated_at: string;
    updated_by_device_id: string;
};

export type SyncSnapshot = JsonObject & {
    sync_protocol_version: number;
    db_schema_version: number;
    snapshot_id: string;
    created_at: string;
    created_by_device_id: string;
    profile: JsonObject & {
        profile_id: string;
        profile_name: string;
        updated_at: string;
    };
    library: Record<string, SnapshotMedia>;
    settings: Record<string, JsonObject>;
    tombstones: JsonObject[];
};

export type SeedRemoteMedia = {
    title: string;
    variant?: string;
    description?: string;
    mediaType?: string;
    status?: string;
    language?: string;
    contentType?: string;
    trackingStatus?: string;
    extraData?: Record<string, unknown>;
};

type FirestoreDocument = {
    name: string;
    fields?: Record<string, Record<string, unknown>>;
    updateTime?: string;
};

type SyncAccount = {
    email: string;
    password: string;
    uid: string | null;
    /** True once the account exists (pre-created, or signed up through the app). */
    created: boolean;
};

let account: SyncAccount | null = null;
let timestampCounter = 0;

// ── Session lifecycle (called from the wdio worker hooks) ─────────────────

/**
 * Checks that the emulators are up and prepares a fresh account for this spec.
 * With `precreate`, the account already exists before the app starts (the app
 * then signs in); otherwise the spec creates it through the app's sign-up form.
 * Returns the environment the app needs to use the emulators.
 */
export async function prepareFirebaseSyncSession(options: { precreate: boolean }): Promise<Record<string, string>> {
    await assertEmulatorsReachable();
    account = {
        email: `e2e-${randomUUID().slice(0, 8)}@example.com`,
        password: `pw-${randomUUID()}`,
        uid: null,
        created: false,
    };
    timestampCounter = 0;
    if (options.precreate) {
        const response = await identityToolkit('accounts:signUp', {
            email: account.email,
            password: account.password,
            returnSecureToken: true,
        });
        account.uid = String(response.localId);
        account.created = true;
    }
    return {
        FIREBASE_AUTH_EMULATOR_HOST: AUTH_HOST,
        FIRESTORE_EMULATOR_HOST: FIRESTORE_HOST,
        KECHIMOCHI_FIREBASE_PROJECT_ID: FIREBASE_E2E_PROJECT_ID,
    };
}

export function endFirebaseSyncSession(): void {
    account = null;
}

export function getSyncAccount(): { email: string; password: string; exists: boolean } {
    const current = requireAccount();
    return { email: current.email, password: current.password, exists: current.created };
}

/** Called by the UI helpers once the app has created the account. */
export function markSyncAccountCreated(): void {
    requireAccount().created = true;
}

async function accountUid(): Promise<string> {
    const current = requireAccount();
    if (current.uid) {
        return current.uid;
    }
    // Created through the app's sign-up form: look the uid up by signing in.
    const response = await identityToolkit('accounts:signInWithPassword', {
        email: current.email,
        password: current.password,
        returnSecureToken: true,
    });
    current.uid = String(response.localId);
    return current.uid;
}

/** Disables the account in the Auth emulator, e.g. to simulate a revoked session. */
export async function setSyncAccountDisabled(disabled: boolean): Promise<void> {
    const uid = await accountUid();
    await emulatorFetch(
        `http://${AUTH_HOST}/identitytoolkit.googleapis.com/v1/projects/${FIREBASE_E2E_PROJECT_ID}/accounts:update`,
        { method: 'POST', body: JSON.stringify({ localId: uid, disableUser: disabled }) },
    );
}

function requireAccount(): SyncAccount {
    if (!account) {
        throw new Error('No Firebase e2e session: this spec is not registered with needsFirebaseSync');
    }
    return account;
}

// ── Emulator REST plumbing ────────────────────────────────────────────────

async function assertEmulatorsReachable(): Promise<void> {
    for (const [label, url] of [
        ['Auth', `http://${AUTH_HOST}/`],
        ['Firestore', `http://${FIRESTORE_HOST}/`],
    ]) {
        try {
            await fetch(url, { signal: AbortSignal.timeout(3_000) });
        } catch {
            throw new Error(
                `The Firebase ${label} emulator is not reachable at ${url}. Start it with `
                + `"firebase emulators:start --project ${FIREBASE_E2E_PROJECT_ID} --only auth,firestore" `
                + 'or run scripts/e2e-desktop-docker.sh.',
            );
        }
    }
}

async function emulatorFetch(url: string, init: RequestInit = {}): Promise<unknown> {
    const response = await fetch(url, { ...init, headers: { ...ADMIN_HEADERS, ...(init.headers ?? {}) } });
    const text = await response.text();
    if (!response.ok) {
        const error = new Error(`Firebase emulator request failed (${response.status}) ${url}: ${text}`);
        (error as Error & { status?: number }).status = response.status;
        throw error;
    }
    return text ? JSON.parse(text) : {};
}

async function identityToolkit(method: string, body: JsonObject): Promise<JsonObject> {
    return await emulatorFetch(
        `http://${AUTH_HOST}/identitytoolkit.googleapis.com/v1/${method}?key=e2e`,
        { method: 'POST', body: JSON.stringify(body) },
    ) as JsonObject;
}

async function getDocument(path: string): Promise<FirestoreDocument | null> {
    try {
        return await emulatorFetch(`${DOCUMENTS_ROOT}/${path}`) as FirestoreDocument;
    } catch (error) {
        if ((error as { status?: number }).status === 404) {
            return null;
        }
        throw error;
    }
}

async function listCollection(path: string): Promise<FirestoreDocument[]> {
    const documents: FirestoreDocument[] = [];
    let pageToken = '';
    do {
        const query = new URLSearchParams({ pageSize: '300' });
        if (pageToken) {
            query.set('pageToken', pageToken);
        }
        const page = await emulatorFetch(`${DOCUMENTS_ROOT}/${path}?${query}`) as {
            documents?: FirestoreDocument[];
            nextPageToken?: string;
        };
        documents.push(...(page.documents ?? []));
        pageToken = page.nextPageToken ?? '';
    } while (pageToken);
    return documents;
}

async function commit(writes: JsonObject[]): Promise<void> {
    await emulatorFetch(`${DOCUMENTS_ROOT}:commit`, { method: 'POST', body: JSON.stringify({ writes }) });
}

function stringField(document: FirestoreDocument, field: string): string {
    const value = document.fields?.[field]?.stringValue;
    if (typeof value !== 'string') {
        throw new Error(`Document ${document.name} has no string field ${field}`);
    }
    return value;
}

function integerField(document: FirestoreDocument, field: string): number {
    return Number(document.fields?.[field]?.integerValue);
}

// ── Account data layout (mirrors sync_firebase.rs) ────────────────────────

function profilePath(uid: string, profileId: string): string {
    return `users/${uid}/profiles/${profileId}`;
}

function snapshotPath(uid: string, profileId: string, snapshotId: string): string {
    return `users/${uid}/snapshots/${profileId}.${snapshotId}`;
}

function chunkPath(objectPath: string, index: number): string {
    return `${objectPath}/chunks/${String(index).padStart(5, '0')}`;
}

function computeSha256Hex(bytes: Buffer): string {
    return createHash('sha256').update(bytes).digest('hex');
}

async function readChunkedObject(path: string): Promise<Buffer> {
    const metadata = await getDocument(path);
    if (!metadata || metadata.fields?.complete?.booleanValue !== true) {
        throw new Error(`Cloud object ${path} is missing or incomplete`);
    }
    const chunks: Buffer[] = [];
    for (let index = 0; index < integerField(metadata, 'chunk_count'); index += 1) {
        const chunk = await getDocument(chunkPath(path, index));
        const data = chunk?.fields?.data?.bytesValue;
        if (typeof data !== 'string') {
            throw new Error(`Cloud object ${path} is missing chunk ${index}`);
        }
        chunks.push(Buffer.from(data, 'base64'));
    }
    const bytes = Buffer.concat(chunks);
    if (bytes.length !== integerField(metadata, 'size') || computeSha256Hex(bytes) !== stringField(metadata, 'sha256')) {
        throw new Error(`Cloud object ${path} failed its integrity check`);
    }
    return bytes;
}

/** Same protocol as the app: metadata (incomplete), chunks, metadata (complete). */
async function writeChunkedObject(path: string, bytes: Buffer, contentType: string): Promise<void> {
    const chunkCount = Math.ceil(bytes.length / CHUNK_BYTES);
    const metadata = (complete: boolean) => ({
        update: {
            name: `${DOCUMENT_NAME_ROOT}/${path}`,
            fields: {
                size: { integerValue: String(bytes.length) },
                sha256: { stringValue: computeSha256Hex(bytes) },
                chunk_count: { integerValue: String(chunkCount) },
                content_type: { stringValue: contentType },
                complete: { booleanValue: complete },
            },
        },
    });
    await commit([metadata(false)]);
    for (let index = 0; index < chunkCount; index += 1) {
        await commit([{
            update: {
                name: `${DOCUMENT_NAME_ROOT}/${chunkPath(path, index)}`,
                fields: {
                    data: { bytesValue: bytes.subarray(index * CHUNK_BYTES, (index + 1) * CHUNK_BYTES).toString('base64') },
                },
            },
        }]);
    }
    await commit([metadata(true)]);
}

async function readManifestDocument(uid: string, profileId: string): Promise<{ manifest: RemoteManifest; updateTime: string } | null> {
    const document = await getDocument(profilePath(uid, profileId));
    if (!document) {
        return null;
    }
    return {
        manifest: JSON.parse(stringField(document, 'manifest_json')) as RemoteManifest,
        updateTime: document.updateTime ?? '',
    };
}

/**
 * Publishes `snapshot` and points the manifest at it, compare-and-swap on the
 * manifest's update time just like a real device.
 */
async function publishRemoteProfile(
    uid: string,
    manifest: RemoteManifest,
    snapshot: SyncSnapshot,
    expectedUpdateTime: string | null,
): Promise<void> {
    const snapshotJson = Buffer.from(JSON.stringify(snapshot), 'utf8');
    await writeChunkedObject(
        snapshotPath(uid, manifest.profile_id, snapshot.snapshot_id),
        gzipSync(snapshotJson),
        'application/gzip',
    );
    const published: RemoteManifest = {
        ...manifest,
        profile_name: snapshot.profile.profile_name,
        snapshot_id: snapshot.snapshot_id,
        snapshot_sha256: computeSha256Hex(snapshotJson),
    };
    await commit([{
        update: {
            name: `${DOCUMENT_NAME_ROOT}/${profilePath(uid, manifest.profile_id)}`,
            fields: {
                manifest_json: { stringValue: JSON.stringify(published) },
                remote_generation: { integerValue: String(published.remote_generation) },
                snapshot_id: { stringValue: published.snapshot_id },
                updated_at: { stringValue: published.updated_at },
            },
        },
        currentDocument: expectedUpdateTime ? { updateTime: expectedUpdateTime } : { exists: false },
    }]);
}

function nextTimestamp(): string {
    // Strictly increasing and later than anything the app wrote so far.
    timestampCounter += 1;
    return new Date(Date.now() + timestampCounter * 1000).toISOString();
}

function newId(prefix: string): string {
    return `${prefix}_${randomUUID().replaceAll('-', '').slice(0, 12)}`;
}

function buildMedia(entry: SeedRemoteMedia, uid: string, timestamp: string): SnapshotMedia {
    return {
        uid,
        title: entry.title,
        variant: entry.variant ?? '',
        media_type: entry.mediaType ?? 'Reading',
        status: entry.status ?? 'Active',
        language: entry.language ?? 'Japanese',
        description: entry.description ?? '',
        content_type: entry.contentType ?? 'Novel',
        tracking_status: entry.trackingStatus ?? 'Ongoing',
        extra_data: JSON.stringify(entry.extraData ?? {}),
        cover_blob_sha256: null,
        updated_at: timestamp,
        updated_by_device_id: REMOTE_DEVICE_ID,
        activities: [],
        milestones: [],
    };
}

// ── Spec-facing helpers ───────────────────────────────────────────────────

/** Publishes a profile from "another device"; the account must already exist. */
export async function seedRemoteSyncProfile(options?: {
    profileName?: string;
    media?: SeedRemoteMedia[];
    theme?: string;
}): Promise<string> {
    const uid = await accountUid();
    const profileId = newId('prof');
    const snapshotId = newId('snap');
    const createdAt = nextTimestamp();
    const profileName = options?.profileName ?? 'REMOTEUSER';
    const library: Record<string, SnapshotMedia> = {};
    for (const entry of options?.media ?? []) {
        const mediaUid = newId('uid');
        library[mediaUid] = buildMedia(entry, mediaUid, createdAt);
    }

    const snapshot: SyncSnapshot = {
        sync_protocol_version: 1,
        // An older schema on purpose: the app must upgrade it on its next publish.
        db_schema_version: 4,
        snapshot_id: snapshotId,
        created_at: createdAt,
        created_by_device_id: REMOTE_DEVICE_ID,
        profile: { profile_id: profileId, profile_name: profileName, updated_at: createdAt },
        library,
        settings: options?.theme
            ? { theme: { value: options.theme, updated_at: createdAt, updated_by_device_id: REMOTE_DEVICE_ID } }
            : {},
        tombstones: [],
    };
    const manifest: RemoteManifest = {
        sync_protocol_version: snapshot.sync_protocol_version,
        db_schema_version: snapshot.db_schema_version,
        profile_id: profileId,
        profile_name: profileName,
        snapshot_id: snapshotId,
        snapshot_sha256: '',
        remote_generation: 1,
        updated_at: createdAt,
        last_writer_device_id: REMOTE_DEVICE_ID,
    };
    await publishRemoteProfile(uid, manifest, snapshot, null);
    return profileId;
}

async function listRemoteProfileIds(): Promise<string[]> {
    const uid = await accountUid();
    return (await listCollection(`users/${uid}/profiles`))
        .map((document) => document.name.split('/').pop() ?? '');
}

export async function waitForRemoteProfileCount(expectedCount: number, timeoutMs = 10_000): Promise<void> {
    const startedAt = Date.now();
    let lastCount = -1;
    while (Date.now() - startedAt < timeoutMs) {
        lastCount = (await listRemoteProfileIds()).length;
        if (lastCount === expectedCount) {
            return;
        }
        await new Promise((resolve) => setTimeout(resolve, 200));
    }
    throw new Error(`Timed out waiting for ${expectedCount} remote profile(s); found ${lastCount}`);
}

export async function getSingleRemoteProfileId(): Promise<string> {
    const ids = await listRemoteProfileIds();
    if (ids.length !== 1) {
        throw new Error(`Expected exactly one remote profile, found ${ids.length}`);
    }
    return ids[0];
}

export async function readRemoteProfile(profileId: string): Promise<{ manifest: RemoteManifest; snapshot: SyncSnapshot }> {
    const uid = await accountUid();
    const current = await readManifestDocument(uid, profileId);
    if (!current) {
        throw new Error(`Remote profile ${profileId} not found`);
    }
    return { manifest: current.manifest, snapshot: await readSnapshotOf(uid, profileId, current.manifest) };
}

async function readSnapshotOf(uid: string, profileId: string, manifest: RemoteManifest): Promise<SyncSnapshot> {
    const current = { manifest };
    const gzipped = await readChunkedObject(snapshotPath(uid, profileId, current.manifest.snapshot_id));
    const json = gunzipSync(gzipped);
    if (computeSha256Hex(json) !== current.manifest.snapshot_sha256) {
        throw new Error(`Remote snapshot for ${profileId} does not match its manifest checksum`);
    }
    return JSON.parse(json.toString('utf8')) as SyncSnapshot;
}

/** Number of snapshot objects stored for a profile (pruning keeps this small). */
export async function countRemoteSnapshots(profileId: string): Promise<number> {
    const uid = await accountUid();
    return (await listCollection(`users/${uid}/snapshots`))
        .filter((document) => (document.name.split('/').pop() ?? '').startsWith(`${profileId}.`))
        .length;
}

function findMediaEntry(snapshot: SyncSnapshot, title: string): SnapshotMedia {
    const entry = Object.values(snapshot.library).find((media) => media.title === title);
    if (!entry) {
        throw new Error(`Remote media "${title}" not found`);
    }
    return entry;
}

async function commitRemoteProfileMutation(profileId: string, mutate: (snapshot: SyncSnapshot) => void): Promise<void> {
    const uid = await accountUid();
    const current = await readManifestDocument(uid, profileId);
    if (!current) {
        throw new Error(`Remote profile ${profileId} not found`);
    }
    // Same manifest read as the updateTime used for the compare-and-swap below.
    const snapshot = await readSnapshotOf(uid, profileId, current.manifest);
    const timestamp = nextTimestamp();
    const nextSnapshot = structuredClone(snapshot);
    nextSnapshot.snapshot_id = newId('snap');
    nextSnapshot.created_at = timestamp;
    nextSnapshot.created_by_device_id = REMOTE_DEVICE_ID;
    mutate(nextSnapshot);

    await publishRemoteProfile(uid, {
        ...current.manifest,
        remote_generation: current.manifest.remote_generation + 1,
        updated_at: timestamp,
        last_writer_device_id: REMOTE_DEVICE_ID,
    }, nextSnapshot, current.updateTime);
}

export async function setRemoteMediaDescription(profileId: string, title: string, description: string): Promise<void> {
    await commitRemoteProfileMutation(profileId, (snapshot) => {
        const media = findMediaEntry(snapshot, title);
        media.description = description;
        media.updated_at = snapshot.created_at;
        media.updated_by_device_id = REMOTE_DEVICE_ID;
    });
}

export async function setRemoteExtraDataEntry(
    profileId: string,
    title: string,
    key: string,
    value: string | null,
): Promise<void> {
    await commitRemoteProfileMutation(profileId, (snapshot) => {
        const media = findMediaEntry(snapshot, title);
        const extraData = JSON.parse(media.extra_data || '{}') as Record<string, unknown>;
        if (value === null) {
            delete extraData[key];
        } else {
            extraData[key] = value;
        }
        media.extra_data = JSON.stringify(extraData);
        media.updated_at = snapshot.created_at;
        media.updated_by_device_id = REMOTE_DEVICE_ID;
    });
}

export async function addRemoteMediaWithIndependentUid(profileId: string, entry: SeedRemoteMedia): Promise<string> {
    const mediaUid = newId('uid');
    await commitRemoteProfileMutation(profileId, (snapshot) => {
        snapshot.library[mediaUid] = buildMedia(entry, mediaUid, snapshot.created_at);
    });
    return mediaUid;
}

export async function getRemoteMedia(profileId: string, title: string): Promise<SnapshotMedia> {
    const { snapshot } = await readRemoteProfile(profileId);
    return structuredClone(findMediaEntry(snapshot, title));
}
