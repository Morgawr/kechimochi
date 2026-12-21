import { beforeEach, describe, expect, it, vi } from 'vitest';
import { join, resolve } from 'node:path';
import { DesktopServices } from '../../src/services/desktop';
import { syncAppShell } from '../../src/app_shell';
import { onBackButtonPress } from '@tauri-apps/api/app';
import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import { getCurrentWindow } from '@tauri-apps/api/window';
import { open as tauriOpen, save as tauriSave } from '@tauri-apps/plugin-dialog';
import {
    buildConnectedSyncStatus,
    buildAuthSession,
    buildRemoteSyncProfileSummary,
    buildSyncActionResult,
    buildSyncAttachPreview,
    buildSyncStatus,
} from '../sync-fixtures';

vi.mock('@tauri-apps/api/core', () => ({
    invoke: vi.fn(),
}));

vi.mock('@tauri-apps/api/app', () => ({
    onBackButtonPress: vi.fn(),
}));

vi.mock('@tauri-apps/api/event', () => ({
    listen: vi.fn(() => Promise.resolve(() => undefined)),
}));

const minimize = vi.fn();
const toggleMaximize = vi.fn();
const close = vi.fn();
vi.mock('@tauri-apps/api/window', () => ({
    getCurrentWindow: vi.fn(() => ({
        minimize,
        toggleMaximize,
        close,
    })),
}));

vi.mock('@tauri-apps/plugin-dialog', () => ({
    open: vi.fn(),
    save: vi.fn(),
}));

describe('DesktopServices', () => {
    let services: DesktopServices;
    const SAFE_DIR = resolve(process.cwd(), 'e2e', 'fixtures');
    const SAFE_BACKUP_PATH = join(SAFE_DIR, 'recovery.zip');

    beforeEach(() => {
        services = new DesktopServices();
        vi.clearAllMocks();
        delete (globalThis as Record<string, unknown>).mockOpenPath;
        delete (globalThis as Record<string, unknown>).mockSavePath;
        vi.stubGlobal('navigator', { userAgent: 'Mozilla/5.0 (X11; Linux x86_64) Tauri/2.0' });
        vi.stubGlobal('URL', {
            createObjectURL: vi.fn(() => 'blob:desktop'),
        });
    });

    it('routes bounded dashboard reads through dedicated IPC commands', async () => {
        vi.mocked(invoke).mockResolvedValue({ request_id: 17 });
        const snapshotRequest = { request_id: 17, today: '2026-07-21', heatmap_year: 2026, recent_offset: 0, recent_limit: 15 };
        const rangeRequest = { request_id: 18, start_date: '2026-07-20', end_date: '2026-07-26', bucket: 'day' as const, group_by: 'activity_type' as const };
        const yearRequest = { request_id: 19, year: 2025 };
        const recentRequest = { request_id: 20, offset: 15, limit: 15 };

        await services.getDashboardSnapshot(snapshotRequest);
        await services.getDashboardRange(rangeRequest);
        await services.getDashboardHeatmapYear(yearRequest);
        await services.getDashboardRecentLogs(recentRequest);

        expect(invoke).toHaveBeenNthCalledWith(1, 'get_dashboard_snapshot', { request: snapshotRequest });
        expect(invoke).toHaveBeenNthCalledWith(2, 'get_dashboard_range', { request: rangeRequest });
        expect(invoke).toHaveBeenNthCalledWith(3, 'get_dashboard_heatmap_year', { request: yearRequest });
        expect(invoke).toHaveBeenNthCalledWith(4, 'get_dashboard_recent_logs', { request: recentRequest });
    });

    it('routes atomic library and bounded timeline reads through dedicated IPC commands', async () => {
        vi.mocked(invoke).mockResolvedValue({ request_id: 31 });
        const libraryRequest = { request_id: 31 };
        const timelineRequest = {
            request_id: 32,
            year: null,
            kind: null,
            search_query: '',
            offset: 0,
            limit: 40,
        };

        await services.getLibrarySnapshot(libraryRequest);
        await services.getTimelinePage(timelineRequest);

        expect(invoke).toHaveBeenNthCalledWith(1, 'get_library_snapshot', { request: libraryRequest });
        expect(invoke).toHaveBeenNthCalledWith(2, 'get_timeline_page', { request: timelineRequest });
    });

    it('routes generic database recovery through dedicated IPC commands', async () => {
        const plan = { session_token: 'session', issues: [], media: [] };
        vi.mocked(invoke)
            .mockResolvedValueOnce(plan)
            .mockResolvedValueOnce({ safety_backup_path: '/kechimochi/recovery.zip' });
        const request = {
            session_token: 'session',
            resolutions: [],
            local_storage: '{}',
        };

        await expect(services.getDatabaseRecoveryPlan()).resolves.toEqual(plan);
        await expect(services.applyDatabaseRecovery(request)).resolves.toEqual({
            safety_backup_path: '/kechimochi/recovery.zip',
        });
        expect(invoke).toHaveBeenNthCalledWith(1, 'get_database_recovery_plan');
        expect(invoke).toHaveBeenNthCalledWith(2, 'apply_database_recovery', { request });
    });

    it('formats dev and release app versions correctly', async () => {
        const globals = globalThis as Record<string, unknown>;
        globals.__APP_VERSION__ = '0.1.0-dev.hash123';
        globals.__APP_BUILD_CHANNEL__ = 'dev';
        globals.__APP_RELEASE_STAGE__ = 'beta';

        await expect(services.getAppVersion()).resolves.toBe('0.1.0-dev.hash123');

        globals.__APP_VERSION__ = '0.1.0';
        globals.__APP_BUILD_CHANNEL__ = 'release';

        await expect(services.getAppVersion()).resolves.toBe('0.1.0');
    });

    it('analyzes activities from picked paths and applies reviewed imports', async () => {
        (globalThis as Record<string, unknown>).mockOpenPath = `${SAFE_DIR}/activities.csv`;
        const analysis = { rows: [], groups: [] };
        const request = { rows: [], analyzed_groups: [], resolutions: [] };
        vi.mocked(invoke)
            .mockResolvedValueOnce(analysis)
            .mockResolvedValueOnce(analysis)
            .mockResolvedValueOnce({ imported_count: 3, skipped_count: 1 });
        vi.mocked(tauriOpen).mockResolvedValue(`${SAFE_DIR}/from-dialog.csv`);

        await expect(services.analyzeActivitiesCsvFromPick()).resolves.toEqual(analysis);
        delete (globalThis as Record<string, unknown>).mockOpenPath;
        await expect(services.analyzeActivitiesCsvFromPick()).resolves.toEqual(analysis);
        await expect(services.applyActivityImport(request)).resolves.toEqual({ imported_count: 3, skipped_count: 1 });

        expect(invoke).toHaveBeenNthCalledWith(1, 'analyze_activity_csv', { filePath: `${SAFE_DIR}/activities.csv` });
        expect(invoke).toHaveBeenNthCalledWith(2, 'analyze_activity_csv', { filePath: `${SAFE_DIR}/from-dialog.csv` });
        expect(invoke).toHaveBeenNthCalledWith(3, 'apply_activity_import', { request });
    });

    it('returns null or false when import/export dialogs are cancelled', async () => {
        vi.mocked(tauriOpen).mockResolvedValue(null);
        vi.mocked(tauriSave).mockResolvedValue(null);

        await expect(services.analyzeActivitiesCsvFromPick()).resolves.toBeNull();
        await expect(services.pickAndExportFullBackup('{}', '1.0.0')).resolves.toBe(false);
        await expect(services.pickAndUploadProfilePicture()).resolves.toBeNull();
    });

    it('exports media and full backups through invoke', async () => {
        vi.mocked(tauriSave)
            .mockResolvedValueOnce(`${SAFE_DIR}/library.csv`)
            .mockResolvedValueOnce(`${SAFE_DIR}/backup.zip`);
        vi.mocked(invoke).mockResolvedValueOnce(12).mockResolvedValueOnce(undefined);

        await expect(services.exportMediaLibrary('TESTUSER')).resolves.toBe(12);
        await expect(services.pickAndExportFullBackup('{"theme":"molokai"}', '1.0.0')).resolves.toBe(true);

        expect(invoke).toHaveBeenNthCalledWith(1, 'export_media_csv', { filePath: `${SAFE_DIR}/library.csv` });
        expect(invoke).toHaveBeenNthCalledWith(2, 'export_full_backup', {
            filePath: `${SAFE_DIR}/backup.zip`,
            localStorage: '{"theme":"molokai"}',
            version: '1.0.0',
        });
    });

    it('uses direct file paths or picker fallbacks for milestone import/export', async () => {
        vi.mocked(invoke).mockResolvedValueOnce(4).mockResolvedValueOnce(9).mockResolvedValueOnce(6).mockResolvedValueOnce(2);
        vi.mocked(tauriSave).mockResolvedValue(`${SAFE_DIR}/milestones.csv`);
        vi.mocked(tauriOpen).mockResolvedValue(`${SAFE_DIR}/import.csv`);

        await expect(services.exportMilestonesCsv(`${SAFE_DIR}/direct.csv`)).resolves.toBe(4);
        await expect(services.exportMilestonesCsv('')).resolves.toBe(9);
        await expect(services.importMilestonesCsv(`${SAFE_DIR}/direct.csv`)).resolves.toBe(6);
        await expect(services.importMilestonesCsv('')).resolves.toBe(2);
    });

    it('returns zero for milestone picker flows when no file is chosen', async () => {
        vi.mocked(tauriSave).mockResolvedValue(null);
        vi.mocked(tauriOpen).mockResolvedValue(null);

        await expect(services.exportMilestonesCsv('')).resolves.toBe(0);
        await expect(services.importMilestonesCsv('')).resolves.toBe(0);
    });

    it('loads cover images from bytes and handles read errors', async () => {
        vi.mocked(invoke).mockResolvedValueOnce([1, 2, 3]).mockRejectedValueOnce(new Error('missing file'));

        await expect(services.loadCoverImage(`${SAFE_DIR}/cover.png`)).resolves.toBe('blob:desktop');
        await expect(services.loadCoverImage(`${SAFE_DIR}/missing.png`)).resolves.toBeNull();
        await expect(services.loadCoverImage('')).resolves.toBeNull();
    });

    it('gets, uploads, and deletes profile pictures via invoke', async () => {
        vi.mocked(invoke)
            .mockResolvedValueOnce(false)
            .mockResolvedValueOnce({ mime_type: 'image/png', base64_data: 'abc', byte_size: 3, width: 1, height: 1, updated_at: '2026-03-23T00:00:00Z' })
            .mockResolvedValueOnce({ mime_type: 'image/png', base64_data: 'abc', byte_size: 3, width: 1, height: 1, updated_at: '2026-03-23T00:00:00Z' })
            .mockResolvedValueOnce(undefined);
        vi.mocked(tauriOpen).mockResolvedValue(`${SAFE_DIR}/avatar.png`);

        await expect(services.shouldSkipLegacyLocalProfileMigration()).resolves.toBe(false);
        await expect(services.getProfilePicture()).resolves.toMatchObject({ mime_type: 'image/png' });
        await expect(services.pickAndUploadProfilePicture()).resolves.toMatchObject({ width: 1 });
        await expect(services.deleteProfilePicture()).resolves.toBeUndefined();

        expect(invoke).toHaveBeenNthCalledWith(1, 'should_skip_legacy_local_profile_migration');
        expect(invoke).toHaveBeenNthCalledWith(2, 'get_profile_picture');
        expect(invoke).toHaveBeenNthCalledWith(3, 'upload_profile_picture', { path: `${SAFE_DIR}/avatar.png` });
        expect(invoke).toHaveBeenNthCalledWith(4, 'delete_profile_picture');
    });

    it('routes sync actions through invoke', async () => {
        vi.mocked(invoke)
            .mockResolvedValueOnce(buildSyncStatus())
            .mockResolvedValueOnce(buildAuthSession({ email: 'user@example.com' }))
            .mockResolvedValueOnce(buildAuthSession({ email: 'new@example.com' }))
            .mockResolvedValueOnce(buildAuthSession({ email: 'user@example.com' }))
            .mockResolvedValueOnce(undefined)
            .mockResolvedValueOnce(undefined)
            .mockResolvedValueOnce(undefined)
            .mockResolvedValueOnce([buildRemoteSyncProfileSummary({ profile_name: 'Desk', last_writer_device_id: 'dev_1' })])
            .mockResolvedValueOnce(buildSyncAttachPreview({
                profile_name: 'Desk',
                local_only_media_count: 1,
                remote_only_media_count: 2,
                potential_duplicate_titles: ['Foo'],
                conflict_count: 1,
            }))
            .mockResolvedValueOnce(buildSyncActionResult({ published_snapshot_id: 'snap_2' }))
            .mockResolvedValueOnce(buildSyncActionResult({
                sync_status: { state: 'dirty' },
                remote_changed: true,
            }))
            .mockResolvedValueOnce(buildSyncActionResult({
                published_snapshot_id: 'snap_3',
                remote_changed: true,
            }))
            .mockResolvedValueOnce(buildSyncActionResult({
                safety_backup_path: SAFE_BACKUP_PATH,
                remote_changed: true,
            }))
            .mockResolvedValueOnce(buildSyncActionResult({
                safety_backup_path: SAFE_BACKUP_PATH,
                published_snapshot_id: 'snap_4',
            }))
            .mockResolvedValueOnce([{ kind: 'media_field_conflict', conflict_token: 'conflict_0', media_uid: 'uid_1', field_name: 'title', base_value: null, local_value: 'A', remote_value: 'B' }])
            .mockResolvedValueOnce(buildSyncActionResult({
                sync_status: { state: 'dirty', conflict_count: 0 },
            }));

        await expect(services.getSyncStatus()).resolves.toMatchObject({ state: 'disconnected' });
        await expect(services.getAuthSession()).resolves.toMatchObject({ device_id: 'dev_1', email: 'user@example.com' });
        await expect(services.signUp('new@example.com', 'pass123')).resolves.toMatchObject({ email: 'new@example.com' });
        await expect(services.signIn('user@example.com', 'pass123')).resolves.toMatchObject({ email: 'user@example.com' });
        await expect(services.sendPasswordReset('user@example.com')).resolves.toBeUndefined();
        await expect(services.signOut()).resolves.toBeUndefined();
        await expect(services.deleteAccount('pass123')).resolves.toBeUndefined();
        await expect(services.listRemoteSyncProfiles()).resolves.toHaveLength(1);
        await expect(services.previewAttachRemoteSyncProfile('prof_1')).resolves.toMatchObject({ conflict_count: 1 });
        await expect(services.createRemoteSyncProfile()).resolves.toMatchObject({ published_snapshot_id: 'snap_2' });
        await expect(services.attachRemoteSyncProfile('prof_1')).resolves.toMatchObject({ remote_changed: true });
        await expect(services.runSync()).resolves.toMatchObject({ published_snapshot_id: 'snap_3' });
        await expect(services.replaceLocalFromRemote()).resolves.toMatchObject({ safety_backup_path: SAFE_BACKUP_PATH });
        await expect(services.forcePublishLocalAsRemote()).resolves.toMatchObject({ published_snapshot_id: 'snap_4' });
        await expect(services.getSyncConflicts()).resolves.toEqual([
            expect.objectContaining({ conflict_token: 'conflict_0' }),
        ]);
        await expect(services.resolveSyncConflict(0, 'conflict_0', { kind: 'media_field', side: 'local' })).resolves.toMatchObject({
            sync_status: buildConnectedSyncStatus({ state: 'dirty', conflict_count: 0 }),
        });

        expect(invoke).toHaveBeenNthCalledWith(1, 'get_sync_status');
        expect(invoke).toHaveBeenNthCalledWith(2, 'auth_get_session');
        expect(invoke).toHaveBeenNthCalledWith(3, 'auth_sign_up', { email: 'new@example.com', password: 'pass123' });
        expect(invoke).toHaveBeenNthCalledWith(4, 'auth_sign_in', { email: 'user@example.com', password: 'pass123' });
        expect(invoke).toHaveBeenNthCalledWith(5, 'auth_send_password_reset', { email: 'user@example.com' });
        expect(invoke).toHaveBeenNthCalledWith(6, 'auth_sign_out');
        expect(invoke).toHaveBeenNthCalledWith(7, 'auth_delete_account', { password: 'pass123' });
        expect(invoke).toHaveBeenNthCalledWith(8, 'list_remote_sync_profiles');
        expect(invoke).toHaveBeenNthCalledWith(9, 'preview_attach_remote_sync_profile', { profileId: 'prof_1' });
        expect(invoke).toHaveBeenNthCalledWith(10, 'create_remote_sync_profile');
        expect(invoke).toHaveBeenNthCalledWith(11, 'attach_remote_sync_profile', { profileId: 'prof_1' });
        expect(invoke).toHaveBeenNthCalledWith(12, 'run_sync');
        expect(invoke).toHaveBeenNthCalledWith(13, 'replace_local_from_remote');
        expect(invoke).toHaveBeenNthCalledWith(14, 'force_publish_local_as_remote');
        expect(invoke).toHaveBeenNthCalledWith(15, 'get_sync_conflicts');
        expect(invoke).toHaveBeenNthCalledWith(16, 'resolve_sync_conflict', {
            conflictIndex: 0,
            conflictToken: 'conflict_0',
            resolution: { kind: 'media_field', side: 'local' },
        });
    });

    it('subscribes to sync progress events through Tauri listen', async () => {
        const listener = vi.fn();
        const unlisten = vi.fn();
        vi.mocked(listen).mockResolvedValueOnce(unlisten);

        const result = await services.subscribeSyncProgress(listener);

        expect(listen).toHaveBeenCalledWith('sync-progress', expect.any(Function));
        expect(result).toBe(unlisten);
    });

    it('caches the current window and saves state before closing it', async () => {
        services.minimizeWindow();
        services.maximizeWindow();
        services.closeWindow();

        await vi.waitFor(() => expect(close).toHaveBeenCalled());
        expect(getCurrentWindow).toHaveBeenCalledTimes(1);
        expect(minimize).toHaveBeenCalled();
        expect(toggleMaximize).toHaveBeenCalled();
        expect(invoke).toHaveBeenCalledWith('plugin:window-state|save_window_state', { flags: null });
    });

    it('minimizes the app when closing on Android', () => {
        vi.stubGlobal('navigator', { userAgent: 'Mozilla/5.0 (Linux; Android 15; Pixel 8) Tauri/2.0' });

        new DesktopServices().closeWindow();

        expect(minimize).toHaveBeenCalledTimes(1);
        expect(close).not.toHaveBeenCalled();
    });

    it('subscribes system back through the Tauri close-requested hook', async () => {
        const handler = vi.fn().mockResolvedValue(true);
        const unregister = vi.fn().mockResolvedValue(undefined);
        vi.stubGlobal('navigator', { userAgent: 'Mozilla/5.0 (Linux; Android 15; Pixel 8) Tauri/2.0' });
        vi.mocked(onBackButtonPress).mockImplementationOnce(async (listener) => {
            await listener({ canGoBack: false });
            return { plugin: 'App', event: 'backButtonPress', channelId: 0, unregister };
        });

        const result = await services.subscribeSystemBack(handler);

        expect(onBackButtonPress).toHaveBeenCalledTimes(1);
        expect(handler).toHaveBeenCalledTimes(1);
        result();
        expect(unregister).toHaveBeenCalledTimes(1);
    });

    it('does not subscribe system back on non-Android runtimes', async () => {
        const handler = vi.fn();

        const result = await services.subscribeSystemBack(handler);

        expect(onBackButtonPress).not.toHaveBeenCalled();
        result();
    });

    it('reports desktop runtime and proxies remote fetch helpers', async () => {
        vi.mocked(invoke).mockResolvedValueOnce('json-data').mockResolvedValueOnce([9, 8, 7]);

        expect(services.isDesktop()).toBe(true);
        expect(services.supportsLocalHttpApi()).toBe(true);
        expect(services.supportsWindowControls()).toBe(true);
        await expect(services.fetchExternalJson('https://example.com', 'GET')).resolves.toBe('json-data');
        await expect(services.fetchRemoteBytes('https://example.com/img')).resolves.toEqual([9, 8, 7]);
    });

    it('disables window controls for Android runtimes', () => {
        vi.stubGlobal('navigator', { userAgent: 'Mozilla/5.0 (Linux; Android 15; Pixel 8) Tauri/2.0' });

        const androidServices = new DesktopServices();
        expect(androidServices.supportsLocalHttpApi()).toBe(false);
        expect(androidServices.supportsWindowControls()).toBe(false);
        expect(androidServices.supportsReportCardExport()).toBe(false);
    });

    it('detects iPhone WKWebView as mobile-app and disables desktop-only capabilities', async () => {
        vi.stubGlobal('navigator', {
            userAgent: 'Mozilla/5.0 (iPhone; CPU iPhone OS 18_2 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Mobile/15E148',
            maxTouchPoints: 5,
        });
        document.body.innerHTML = '<div id="desktop-title-bar"></div>';
        delete document.body.dataset.runtime;

        const iosServices = new DesktopServices();
        expect(iosServices.isDesktop()).toBe(true);
        expect(iosServices.supportsWindowControls()).toBe(false);
        expect(iosServices.supportsLocalHttpApi()).toBe(false);
        expect(iosServices.supportsReportCardExport()).toBe(false);

        syncAppShell(iosServices.isDesktop(), iosServices.supportsWindowControls());
        expect(document.body.dataset.runtime).toBe('mobile-app');
        expect(document.getElementById('desktop-title-bar')).toBeNull();

        iosServices.closeWindow();
        expect(minimize).not.toHaveBeenCalled();
        expect(close).not.toHaveBeenCalled();
        expect(invoke).not.toHaveBeenCalledWith('plugin:window-state|save_window_state', expect.anything());

        const unsubscribe = await iosServices.subscribeSystemBack(vi.fn());
        expect(onBackButtonPress).not.toHaveBeenCalled();
        unsubscribe();
    });

    it('detects iPadOS desktop-mode UA via maxTouchPoints while keeping macOS desktop unchanged', () => {
        vi.stubGlobal('navigator', {
            userAgent: 'Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko)',
            maxTouchPoints: 5,
        });

        const ipadServices = new DesktopServices();
        expect(ipadServices.supportsWindowControls()).toBe(false);
        expect(ipadServices.supportsLocalHttpApi()).toBe(false);
        expect(ipadServices.supportsReportCardExport()).toBe(false);

        vi.stubGlobal('navigator', {
            userAgent: 'Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko)',
            maxTouchPoints: 0,
        });

        const macServices = new DesktopServices();
        expect(macServices.supportsWindowControls()).toBe(true);
        expect(macServices.supportsLocalHttpApi()).toBe(true);
        expect(macServices.supportsReportCardExport()).toBe(true);
    });

    it('invokes auth_sign_in on Android runtimes', async () => {
        vi.stubGlobal('navigator', { userAgent: 'Mozilla/5.0 (Linux; Android 15; Pixel 8) Tauri/2.0' });
        vi.mocked(invoke).mockResolvedValueOnce(buildAuthSession());

        await expect(new DesktopServices().signIn('sync@example.com', 'pass123')).resolves.toMatchObject({ device_id: 'dev_1' });

        expect(invoke).toHaveBeenCalledWith('auth_sign_in', { email: 'sync@example.com', password: 'pass123' });
    });

    it('loads timeline events through invoke', async () => {
        vi.mocked(invoke).mockResolvedValue([{ kind: 'started', mediaId: 1 }]);

        await expect(services.getTimelineEvents()).resolves.toEqual([{ kind: 'started', mediaId: 1 }]);
        expect(invoke).toHaveBeenCalledWith('get_timeline_events');
    });

    it('prefers mockExternalJSON for external JSON requests when present', async () => {
        (globalThis as unknown as { mockExternalJSON?: Record<string, unknown> }).mockExternalJSON = {
            'api.github.com/repos/Morgawr/kechimochi/releases': [{ tag_name: 'v9.9.9' }],
        };

        await expect(
            services.fetchExternalJson('https://api.github.com/repos/Morgawr/kechimochi/releases?per_page=20', 'GET')
        ).resolves.toBe('[{"tag_name":"v9.9.9"}]');
        expect(invoke).not.toHaveBeenCalled();

        delete (globalThis as unknown as { mockExternalJSON?: Record<string, unknown> }).mockExternalJSON;
    });
});
