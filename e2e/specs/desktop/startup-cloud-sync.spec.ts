// Runs against the Firebase Auth + Firestore emulators. The account and its
// cloud profile exist before the app starts (another device created them), so
// a fresh install signs in from the first-run prompt and imports the profile.
import { waitForAppReady } from '../../helpers/setup.js';
import { navigateTo, verifyActiveView } from '../../helpers/navigation.js';
import { isMediaVisible } from '../../helpers/library.js';
import {
  completeFirstRunSyncImport,
  openCloudSyncCard,
  runSyncNow,
  waitForSyncCardText,
} from '../../helpers/sync.js';
import { readRemoteProfile, seedRemoteSyncProfile, waitForRemoteProfileCount } from '../../helpers/firebase-sync.js';

const REMOTE_PROFILE_NAME = 'REMOTEUSER';
const REMOTE_MEDIA_TITLE = 'Remote First Sync Title';
const REMOTE_DESCRIPTION = 'Imported on first run from the account\'s existing cloud profile.';

describe('CUJ: Startup Cloud Sync', () => {
  let remoteProfileId = '';

  before(async () => {
    remoteProfileId = await seedRemoteSyncProfile({
      profileName: REMOTE_PROFILE_NAME,
      media: [{
        title: REMOTE_MEDIA_TITLE,
        description: REMOTE_DESCRIPTION,
        mediaType: 'Reading',
        contentType: 'Novel',
      }],
      theme: 'molokai',
    });

    await waitForRemoteProfileCount(1);
    await waitForAppReady(30_000, { seedLocalProfile: false });
  });

  it('should import an existing remote profile from the first-run onboarding flow', async () => {
    const initialPrompt = $('#initial-prompt-input');
    await initialPrompt.waitForDisplayed({ timeout: 10_000 });
    expect(await $('#initial-prompt-sync').isDisplayed()).toBe(true);

    await completeFirstRunSyncImport(REMOTE_PROFILE_NAME);

    expect(await verifyActiveView('dashboard')).toBe(true);
    expect((await readRemoteProfile(remoteProfileId)).snapshot.profile.profile_name).toBe(REMOTE_PROFILE_NAME);

    await navigateTo('media');
    expect(await verifyActiveView('media')).toBe(true);
    await browser.waitUntil(async () => await isMediaVisible(REMOTE_MEDIA_TITLE), {
      timeout: 15_000,
      timeoutMsg: `Remote media "${REMOTE_MEDIA_TITLE}" was not imported during first-run sync`,
    });

    await navigateTo('profile');
    expect(await verifyActiveView('profile')).toBe(true);
    await browser.waitUntil(async () => (await $('#profile-name').getText()) === REMOTE_PROFILE_NAME, {
      timeout: 10_000,
      timeoutMsg: `Profile heading did not become ${REMOTE_PROFILE_NAME}`,
    });

    await openCloudSyncCard();
    await waitForSyncCardText('Connected');
    await waitForSyncCardText('Sync profile');
    await waitForSyncCardText(REMOTE_PROFILE_NAME);
    await browser.waitUntil(async () => (await $('body').getAttribute('data-theme')) === 'molokai', {
      timeout: 10_000,
      timeoutMsg: 'Remote theme did not apply after first-run sync import',
    });
  });

  it('should transparently publish the legacy cloud profile at schema v8', async () => {
    await navigateTo('profile');
    await runSyncNow('Cloud Sync completed successfully');

    const upgraded = await readRemoteProfile(remoteProfileId);
    expect(upgraded.manifest.db_schema_version).toBe(8);
    expect(upgraded.snapshot.db_schema_version).toBe(8);
  });
});
