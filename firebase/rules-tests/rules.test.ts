import { readFileSync } from 'node:fs';
import { dirname, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import {
  assertFails,
  assertSucceeds,
  initializeTestEnvironment,
  type RulesTestEnvironment,
} from '@firebase/rules-unit-testing';
import { Bytes, deleteDoc, doc, getDoc, setDoc, setLogLevel } from 'firebase/firestore';
import { afterAll, beforeAll, beforeEach, describe, expect, it } from 'vitest';

const __dirname = dirname(fileURLToPath(import.meta.url));
const repoRoot = resolve(__dirname, '../..');

const PROJECT_ID = 'demo-kechimochi';
const USER_A = 'user-a';
const USER_B = 'user-b';
const PROFILE_DOC_PATH = `users/${USER_A}/profiles/p1`;
const BLOB_PATH = `users/${USER_A}/blobs/e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855`;
// Covers and snapshots are chunked objects: a metadata doc plus chunk docs.
const BLOB_CHUNK_PATH = `${BLOB_PATH}/chunks/00000`;
const SNAPSHOT_CHUNK_PATH = `users/${USER_A}/snapshots/p1.s1/chunks/00000`;

let testEnv: RulesTestEnvironment;

beforeAll(async () => {
  setLogLevel('error');

  testEnv = await initializeTestEnvironment({
    projectId: PROJECT_ID,
    firestore: {
      rules: readFileSync(resolve(repoRoot, 'firestore.rules'), 'utf8'),
    },
  });
});

beforeEach(async () => {
  await testEnv.clearFirestore();
});

afterAll(async () => {
  if (testEnv) {
    await testEnv.cleanup();
  }
});

describe('firestore.rules', () => {
  it('allows owner to write and read own profile doc users/{uid}/profiles/p1', async () => {
    const dbA = testEnv.authenticatedContext(USER_A).firestore();
    const profileRef = doc(dbA, PROFILE_DOC_PATH);

    await assertSucceeds(
      setDoc(profileRef, {
        profileId: 'p1',
        updatedAt: 1700000000,
      }),
    );

    const snapshot = await assertSucceeds(getDoc(profileRef));
    expect(snapshot.exists()).toBe(true);
    expect(snapshot.data()?.profileId).toBe('p1');
  });

  it('denies another signed-in user from reading or writing owner profile doc', async () => {
    await testEnv.withSecurityRulesDisabled(async (context) => {
      await setDoc(doc(context.firestore(), PROFILE_DOC_PATH), {
        profileId: 'p1',
      });
    });

    const dbB = testEnv.authenticatedContext(USER_B).firestore();
    const profileRefB = doc(dbB, PROFILE_DOC_PATH);

    await assertFails(getDoc(profileRefB));
    await assertFails(setDoc(profileRefB, { profileId: 'p1', tampered: true }));
  });

  it('denies unauthenticated user from reading or writing profile doc', async () => {
    await testEnv.withSecurityRulesDisabled(async (context) => {
      await setDoc(doc(context.firestore(), PROFILE_DOC_PATH), {
        profileId: 'p1',
      });
    });

    const unauthDb = testEnv.unauthenticatedContext().firestore();
    const profileRefUnauth = doc(unauthDb, PROFILE_DOC_PATH);

    await assertFails(getDoc(profileRefUnauth));
    await assertFails(setDoc(profileRefUnauth, { profileId: 'p1' }));
  });
});

describe('firestore.rules for chunked objects', () => {
  it('allows the owner to write, read and delete blob and snapshot chunks', async () => {
    const dbA = testEnv.authenticatedContext(USER_A).firestore();
    const payload = Bytes.fromUint8Array(new Uint8Array([1, 2, 3, 4, 5]));

    await assertSucceeds(setDoc(doc(dbA, BLOB_PATH), { size: 5, complete: false }));
    for (const path of [BLOB_CHUNK_PATH, SNAPSHOT_CHUNK_PATH]) {
      const chunkRef = doc(dbA, path);
      await assertSucceeds(setDoc(chunkRef, { data: payload }));
      const snapshot = await assertSucceeds(getDoc(chunkRef));
      expect(snapshot.data()?.data.toUint8Array()).toEqual(new Uint8Array([1, 2, 3, 4, 5]));
      await assertSucceeds(deleteDoc(chunkRef));
    }
  });

  it('denies another signed-in user or a signed-out client access to chunks', async () => {
    await testEnv.withSecurityRulesDisabled(async (context) => {
      const payload = Bytes.fromUint8Array(new Uint8Array([9, 8, 7]));
      await setDoc(doc(context.firestore(), BLOB_CHUNK_PATH), { data: payload });
      await setDoc(doc(context.firestore(), SNAPSHOT_CHUNK_PATH), { data: payload });
    });

    for (const db of [
      testEnv.authenticatedContext(USER_B).firestore(),
      testEnv.unauthenticatedContext().firestore(),
    ]) {
      for (const path of [BLOB_CHUNK_PATH, SNAPSHOT_CHUNK_PATH]) {
        await assertFails(getDoc(doc(db, path)));
        await assertFails(setDoc(doc(db, path), { data: Bytes.fromUint8Array(new Uint8Array([1])) }));
        await assertFails(deleteDoc(doc(db, path)));
      }
    }
  });
});
