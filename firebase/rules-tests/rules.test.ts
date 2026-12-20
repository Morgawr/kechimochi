import { readFileSync } from 'node:fs';
import { dirname, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import {
  assertFails,
  assertSucceeds,
  initializeTestEnvironment,
  type RulesTestEnvironment,
} from '@firebase/rules-unit-testing';
import { doc, getDoc, setDoc, setLogLevel } from 'firebase/firestore';
import { deleteObject, getBytes, ref, uploadBytes } from 'firebase/storage';
import { afterAll, beforeAll, beforeEach, describe, expect, it } from 'vitest';

const __dirname = dirname(fileURLToPath(import.meta.url));
const repoRoot = resolve(__dirname, '../..');

const PROJECT_ID = 'demo-kechimochi';
const USER_A = 'user-a';
const USER_B = 'user-b';
const PROFILE_DOC_PATH = `users/${USER_A}/profiles/p1`;
const BLOB_PATH = `users/${USER_A}/blobs/e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855`;
const OVERSIZE_BLOB_PATH = `users/${USER_A}/blobs/oversize-64mib`;
const MAX_ALLOWED_EXCLUSIVE_BYTES = 64 * 1024 * 1024;

let testEnv: RulesTestEnvironment;

async function deleteStoragePathIfExists(path: string): Promise<void> {
  await testEnv.withSecurityRulesDisabled(async (context) => {
    const storage = context.storage();
    try {
      await deleteObject(ref(storage, path));
    } catch (err: unknown) {
      const code = (err as { code?: string })?.code;
      if (code !== 'storage/object-not-found') {
        throw err;
      }
    }
  });
}

beforeAll(async () => {
  setLogLevel('error');

  testEnv = await initializeTestEnvironment({
    projectId: PROJECT_ID,
    firestore: {
      rules: readFileSync(resolve(repoRoot, 'firestore.rules'), 'utf8'),
    },
    storage: {
      rules: readFileSync(resolve(repoRoot, 'storage.rules'), 'utf8'),
    },
  });
});

beforeEach(async () => {
  await testEnv.clearFirestore();
  await deleteStoragePathIfExists(BLOB_PATH);
  await deleteStoragePathIfExists(OVERSIZE_BLOB_PATH);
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

describe('storage.rules', () => {
  it('allows owner to upload, read, and delete users/{uid}/blobs/<hash>', async () => {
    const storageA = testEnv.authenticatedContext(USER_A).storage();
    const blobRef = ref(storageA, BLOB_PATH);
    const payload = new Uint8Array([1, 2, 3, 4, 5]);

    await assertSucceeds(uploadBytes(blobRef, payload));

    const downloaded = await assertSucceeds(getBytes(blobRef));
    expect(new Uint8Array(downloaded)).toEqual(payload);

    await assertSucceeds(deleteObject(blobRef));
  });

  it('denies another signed-in user from reading or writing owner storage blob', async () => {
    await testEnv.withSecurityRulesDisabled(async (context) => {
      await uploadBytes(ref(context.storage(), BLOB_PATH), new Uint8Array([9, 8, 7]));
    });

    const storageB = testEnv.authenticatedContext(USER_B).storage();
    const blobRefB = ref(storageB, BLOB_PATH);

    await assertFails(getBytes(blobRefB));
    await assertFails(uploadBytes(blobRefB, new Uint8Array([1, 1, 1])));
  });

  it('denies unauthenticated user from reading or writing storage blob', async () => {
    await testEnv.withSecurityRulesDisabled(async (context) => {
      await uploadBytes(ref(context.storage(), BLOB_PATH), new Uint8Array([9, 8, 7]));
    });

    const unauthStorage = testEnv.unauthenticatedContext().storage();
    const blobRefUnauth = ref(unauthStorage, BLOB_PATH);

    await assertFails(getBytes(blobRefUnauth));
    await assertFails(uploadBytes(blobRefUnauth, new Uint8Array([1, 1, 1])));
  });

  it('denies an upload of 64 MiB or more even by the owner', async () => {
    const storageA = testEnv.authenticatedContext(USER_A).storage();
    const oversizeRef = ref(storageA, OVERSIZE_BLOB_PATH);
    const oversizePayload = new Uint8Array(MAX_ALLOWED_EXCLUSIVE_BYTES);

    await assertFails(uploadBytes(oversizeRef, oversizePayload));
  });
});
