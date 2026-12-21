import { dismissAlert, confirmAction, findTopmostVisibleOverlay, getTopmostVisibleOverlay, safeClick, waitForNoActiveOverlays } from './common.js';
import { navigateTo, verifyActiveView } from './navigation.js';
import { setText } from './form-controls.js';
import { getSyncAccount, markSyncAccountCreated } from './firebase-sync.js';

const SYNC_ALERT_TIMEOUT_MS = 20_000;
const SYNC_OVERLAY_TIMEOUT_MS = 6_000;
const SYNC_ENABLEMENT_TIMEOUT_MS = 12_000;
const SYNC_RECOVERY_TIMEOUT_MS = 8_000;

/**
 * Fills in the AichiMochi account form with this spec's emulator account:
 * "Create account" the first time, "Sign in" once the account exists.
 */
export async function completeAuthModal(): Promise<void> {
    const { email, password, exists } = getSyncAccount();
    const form = $('#auth-modal-form');
    await form.waitForDisplayed({ timeout: SYNC_ENABLEMENT_TIMEOUT_MS, timeoutMsg: 'Account sign-in form did not appear' });
    if (!exists) {
        await safeClick('#auth-mode-signup');
        await browser.waitUntil(async () => (await $('#auth-submit').getText()) === 'Create account', {
            timeout: 5_000,
            timeoutMsg: 'Account form did not switch to Create account',
        });
    }
    await setText('#auth-email-input', email);
    await setText('#auth-password-input', password);
    await safeClick('#auth-submit');
    try {
        await browser.waitUntil(async () => !(await form.isExisting()) || !(await form.isDisplayed().catch(() => false)), {
            timeout: SYNC_ALERT_TIMEOUT_MS,
            interval: 200,
        });
    } catch {
        // Read the inline error only now, after the request had its chance to fail.
        const inlineError = await $('#auth-modal-error').getText().catch(() => '');
        throw new Error(`Signing in as ${email} did not finish: ${inlineError || 'no inline error shown'}`);
    }
    if (!exists) {
        markSyncAccountCreated();
    }
}

export async function openCloudSyncCard(): Promise<void> {
    if (!(await verifyActiveView('profile'))) {
        await navigateTo('profile');
    }

    const card = $('#profile-sync-card');
    await card.waitForDisplayed({ timeout: 10_000 });
}

export async function waitForSyncCardText(text: string, timeout = 10_000): Promise<void> {
    await browser.waitUntil(async () => {
        const card = $('#profile-sync-card');
        if (!(await card.isDisplayed().catch(() => false))) {
            return false;
        }
        return (await card.getText()).includes(text);
    }, {
        timeout,
        timeoutMsg: `Cloud Sync card never showed "${text}"`,
    });
}

export async function enableSyncByCreatingNewProfile(): Promise<void> {
    await openCloudSyncCard();
    await waitForSyncCardText('Enable Sync');
    await safeClick('#profile-btn-enable-sync');

    await waitForSyncEnablementOverlay();
    const wizard = await getTopmostVisibleOverlay('#sync-enable-create');
    await safeClick(() => wizard.$('#sync-enable-create'));

    await dismissAlert('Cloud Sync is now enabled', SYNC_ALERT_TIMEOUT_MS);
    await waitForNoActiveOverlays(SYNC_OVERLAY_TIMEOUT_MS);
    await waitForSyncCardText('Sync Now', SYNC_ENABLEMENT_TIMEOUT_MS);
}

export async function enableSyncByAttachingExistingProfile(): Promise<void> {
    await openCloudSyncCard();
    await waitForSyncCardText('Enable Sync');
    await safeClick('#profile-btn-enable-sync');

    await waitForSyncEnablementOverlay();
    const wizard = await getTopmostVisibleOverlay('#sync-enable-attach');
    await safeClick(() => wizard.$('#sync-enable-attach'));

    const preview = await getTopmostVisibleOverlay('#sync-attach-confirm');
    await safeClick(() => preview.$('#sync-attach-confirm'));

    await dismissAlert('The profile was attached successfully', SYNC_ALERT_TIMEOUT_MS);
    await waitForNoActiveOverlays(SYNC_OVERLAY_TIMEOUT_MS);
}

export async function completeFirstRunSyncImport(expectedProfileName: string): Promise<void> {
    const syncButton = $('#initial-prompt-sync');
    await syncButton.waitForDisplayed({
        timeout: 10_000,
        timeoutMsg: 'First-run sync import button did not appear',
    });
    await safeClick(syncButton);

    await waitForSyncEnablementOverlay();
    const wizard = await getTopmostVisibleOverlay('#sync-enable-attach');
    await safeClick(() => wizard.$('#sync-enable-attach'));

    const preview = await getTopmostVisibleOverlay('#sync-attach-confirm');
    await safeClick(() => preview.$('#sync-attach-confirm'));
    await waitForNoActiveOverlays(SYNC_OVERLAY_TIMEOUT_MS);

    await browser.waitUntil(async () => {
        const headerName = await $('#nav-user-name').getText().catch(() => '');
        const dashboardVisible = await $('.dashboard-root').isDisplayed().catch(() => false);
        return dashboardVisible && headerName === expectedProfileName;
    }, {
        timeout: 15_000,
        timeoutMsg: `App did not finish first-run sync import for ${expectedProfileName}`,
    });
}

export async function runSyncNow(expectedAlertText: string): Promise<void> {
    await openCloudSyncCard();
    await dismissMergedStateReminderIfPresent();
    await safeClick('#profile-btn-run-sync');
    try {
        await dismissAlert(expectedAlertText, SYNC_ALERT_TIMEOUT_MS);
    } catch (error) {
        if (!(await dismissMergedStateReminderIfPresent())) {
            throw error;
        }

        await safeClick('#profile-btn-run-sync');
        await dismissAlert(expectedAlertText, SYNC_ALERT_TIMEOUT_MS);
    }

    await dismissMergedStateReminderIfPresent();
    await waitForNoActiveOverlays(SYNC_OVERLAY_TIMEOUT_MS);
}

export async function expandAdvancedRecovery(): Promise<void> {
    await openCloudSyncCard();

    const replaceButton = $('#profile-btn-replace-local-from-remote');
    if (await replaceButton.isDisplayed().catch(() => false)) {
        return;
    }

    await safeClick('#profile-btn-toggle-sync-recovery');
    await replaceButton.waitForDisplayed({ timeout: 5_000 });
}

export async function forcePublishLocal(): Promise<void> {
    await expandAdvancedRecovery();
    await safeClick('#profile-btn-force-publish-local');
    await confirmAction(true);
    await dismissAlert('published as the new cloud snapshot', SYNC_ALERT_TIMEOUT_MS);
    await waitForNoActiveOverlays(SYNC_RECOVERY_TIMEOUT_MS);
}

export async function replaceLocalFromRemote(): Promise<void> {
    await expandAdvancedRecovery();
    await safeClick('#profile-btn-replace-local-from-remote');
    await confirmAction(true);
    await dismissAlert('latest cloud snapshot', SYNC_ALERT_TIMEOUT_MS);
    await waitForNoActiveOverlays(SYNC_RECOVERY_TIMEOUT_MS);
}

export async function openSyncConflictsPanel(): Promise<void> {
    await openCloudSyncCard();
    const button = $('#profile-btn-toggle-sync-conflicts');
    await button.waitForDisplayed({ timeout: 10_000 });
    const label = await button.getText();
    if (!label.includes('Hide Conflicts')) {
        await safeClick(button);
    }

    const panel = $('#profile-sync-conflicts');
    await panel.waitForDisplayed({ timeout: 10_000 });
}

export async function resolveFirstExtraDataConflict(side: 'local' | 'remote'): Promise<void> {
    await openSyncConflictsPanel();
    const selector = `button[data-sync-resolution-kind="extra_data_entry"][data-sync-resolution-side="${side}"]`;
    const button = $(selector);
    await button.waitForDisplayed({ timeout: 10_000 });
    await safeClick(button);
    await dismissAlert('Run Sync Now to publish the merged state', SYNC_ALERT_TIMEOUT_MS);
    await waitForNoActiveOverlays(SYNC_OVERLAY_TIMEOUT_MS);
}

async function dismissMergedStateReminderIfPresent(): Promise<boolean> {
    const overlay = await findTopmostVisibleOverlay('#alert-ok');
    if (!overlay) {
        return false;
    }

    const message = await overlay.$('#alert-body').getText().catch(() => '');
    if (!message.includes('Run Sync Now to publish the merged state')) {
        return false;
    }

    await safeClick(() => overlay.$('#alert-ok'));
    await waitForNoActiveOverlays(SYNC_OVERLAY_TIMEOUT_MS);
    return true;
}

// Long enough to include filling in the account form on the way.
async function waitForSyncEnablementOverlay(timeout = SYNC_ENABLEMENT_TIMEOUT_MS + SYNC_ALERT_TIMEOUT_MS): Promise<void> {
    await browser.waitUntil(async () => {
        const overlayState = await browser.execute(() => {
            const overlays = Array.from(document.querySelectorAll('.modal-overlay.active')).reverse();
            const isVisible = (selector: string, overlay: Element): boolean => {
                const node = overlay.querySelector(selector);
                if (!(node instanceof HTMLElement)) {
                    return false;
                }

                const style = globalThis.getComputedStyle(node);
                const rect = node.getBoundingClientRect();
                return style.display !== 'none'
                    && style.visibility !== 'hidden'
                    && rect.width > 0
                    && rect.height > 0;
            };

            for (const overlay of overlays) {
                if (isVisible('#auth-modal-form', overlay)) {
                    return 'auth';
                }
                if (isVisible('#sync-enable-create', overlay)) {
                    return 'create';
                }
                if (isVisible('#sync-enable-attach', overlay)) {
                    return 'attach';
                }
                if (isVisible('#alert-ok', overlay)) {
                    return 'alert';
                }
            }

            return null;
        });

        if (overlayState === 'auth') {
            await completeAuthModal();
            return false;
        }
        return overlayState !== null;
    }, {
        timeout,
        interval: 200,
        timeoutMsg: 'Cloud Sync enablement did not open a wizard or error alert in time',
    });

    const alertOverlay = await findTopmostVisibleOverlay('#alert-ok');
    if (alertOverlay) {
        const alertBody = alertOverlay.$('#alert-body');
        const message = await alertBody.getText().catch(() => 'Unknown Cloud Sync enablement failure');
        throw new Error(`Enable Sync failed before the wizard opened: ${message}`);
    }
}
