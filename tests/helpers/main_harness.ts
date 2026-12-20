import { vi } from 'vitest';
import { STORAGE_KEYS, SETTING_KEYS } from '../../src/constants';
import { EMPTY_TIMELINE_SUMMARY } from '../../src/timeline/timeline_buckets';

type ActivitySummary = import('../../src/api').ActivitySummary;
type DashboardSnapshotRequest = import('../../src/types').DashboardSnapshotRequest;
type DashboardRangeRequest = import('../../src/types').DashboardRangeRequest;
type DashboardHeatmapYearRequest = import('../../src/types').DashboardHeatmapYearRequest;
type DashboardRecentLogsRequest = import('../../src/types').DashboardRecentLogsRequest;
type LibrarySnapshotRequest = import('../../src/types').LibrarySnapshotRequest;
type TimelinePageRequest = import('../../src/types').TimelinePageRequest;
type ApiModule = typeof import('../../src/api');
type ShowInitialSetupPrompt = typeof import('../../src/profile/modal').showInitialSetupPrompt;
type ShowSyncEnablementWizard = typeof import('../../src/sync_modal').showSyncEnablementWizard;
type ShowAuthModal = typeof import('../../src/auth_modal').showAuthModal;

const defaultActivitySummary: ActivitySummary = {
    id: 0,
    date: '2024-01-01',
    date_precision: 'day',
    duration_minutes: 0,
    characters: 0,
    title: 'T',
    media_id: 1,
    activity_type: 'M',
    language: 'Japanese',
    notes: '',
};

const defaultLocalHttpApiStatus = {
    supported: true,
    enabled: false,
    running: false,
    bindHost: '127.0.0.1',
    port: 3031,
    scope: 'automation' as const,
    allowedOrigins: [],
    url: null,
    lastError: null,
};

function defaultDashboardSnapshot(request: DashboardSnapshotRequest) {
    return {
        request_id: request.request_id,
        settings: {
            chart_type: 'bar' as const,
            group_by: 'activity_type' as const,
            week_start_day: 1,
            migrate_legacy_group_by: false,
            time_range_days: 7,
            metric: 'minutes' as const,
        },
        summary: {
            total_logs: 1,
            total_media: 0,
            logged_days: 1,
            first_activity_date: '2024-01-01',
            last_activity_date: '2024-01-01',
            max_streak: 1,
            current_streak: 0,
            total_minutes: 0,
            total_characters: 0,
            day_scoped_total_minutes: 0,
            day_scoped_total_characters: 0,
            activity_totals: [],
        },
        quick_log_media: [],
        recent_logs: {
            request_id: request.request_id,
            offset: request.recent_offset,
            limit: request.recent_limit,
            total_count: 0,
            items: [],
        },
        heatmap: { request_id: request.request_id, year: request.heatmap_year, days: [] },
        weekday_distribution: {
            start_date: request.today,
            end_date: request.today,
            days: [],
        },
    };
}

function defaultLibrarySnapshot(request: LibrarySnapshotRequest) {
    return {
        request_id: request.request_id,
        settings: {
            hide_archived: false,
            preferred_layout: 'grid' as const,
            grid_zoom: 100,
            group_by_type: false,
            keep_ongoing_first: false,
            keep_archived_last: false,
            sort_stages: '',
        },
        media: [],
        metrics: [],
    };
}

function defaultTimelinePage(request: TimelinePageRequest) {
    return {
        request_id: request.request_id,
        offset: request.offset,
        limit: request.limit,
        total_count: 0,
        all_event_count: 0,
        has_more: false,
        available_years: [],
        ambiguous_titles: [],
        summary: EMPTY_TIMELINE_SUMMARY,
        events: [],
    };
}

export function createMainApiMock() {
    return {
        initializeUserDb: vi.fn(() => Promise.resolve()),
        getUsername: vi.fn(() => Promise.resolve('os-user')),
        getStartupError: vi.fn(() => Promise.resolve(null)),
        getDatabaseRecoveryPlan: vi.fn(() => Promise.resolve(null)),
        applyDatabaseRecovery: vi.fn(() => Promise.resolve({ safety_backup_path: '/kechimochi/recovery.zip' })),
        shouldSkipLegacyLocalProfileMigration: vi.fn(() => Promise.resolve(false)),
        getSetting: vi.fn((key: string) => Promise.resolve(getDefaultSettingValue(key))),
        setSetting: vi.fn(() => Promise.resolve()),
        getProfilePicture: vi.fn(() => Promise.resolve(null)),
        getLogs: vi.fn(() => Promise.resolve([defaultActivitySummary])),
        getLogsForMedia: vi.fn(() => Promise.resolve([])),
        getAllMedia: vi.fn(() => Promise.resolve([])),
        getTimelineEvents: vi.fn(() => Promise.resolve([])),
        getLibrarySnapshot: vi.fn((request: LibrarySnapshotRequest) => Promise.resolve(defaultLibrarySnapshot(request))),
        getTimelinePage: vi.fn((request: TimelinePageRequest) => Promise.resolve(defaultTimelinePage(request))),
        getHeatmap: vi.fn(() => Promise.resolve([{ date: '2024-01-01', total_minutes: 10, total_characters: 0 }])),
        getDashboardSnapshot: vi.fn((request: DashboardSnapshotRequest) => Promise.resolve(defaultDashboardSnapshot(request))),
        getDashboardRange: vi.fn((request: DashboardRangeRequest) => Promise.resolve({
            request_id: request.request_id,
            start_date: request.start_date,
            end_date: request.end_date,
            bucket: request.bucket,
            group_by: request.group_by,
            series: [],
            bucket_totals: [],
            previous_bucket_totals: { bucket: null, total_minutes: 0, total_characters: 0 },
            category_totals: [],
            highlights: [],
        })),
        getDashboardHeatmapYear: vi.fn((request: DashboardHeatmapYearRequest) => Promise.resolve({ request_id: request.request_id, year: request.year, days: [] })),
        getDashboardRecentLogs: vi.fn((request: DashboardRecentLogsRequest) => Promise.resolve({ request_id: request.request_id, offset: request.offset, limit: request.limit, total_count: 0, items: [] })),
        getMilestones: vi.fn(() => Promise.resolve([])),
        getAppVersion: vi.fn(() => Promise.resolve('1.0.0')),
        isDesktop: vi.fn(() => true),
        getLocalHttpApiStatus: vi.fn(() => Promise.resolve(defaultLocalHttpApiStatus)),
        saveLocalHttpApiConfig: vi.fn(() => Promise.resolve(defaultLocalHttpApiStatus)),
        getSyncStatus: vi.fn(() => Promise.resolve({
            state: 'connected_clean',
            authenticated: true,
            sync_profile_id: 'prof_1',
            profile_name: 'Remote User',
            account_email: 'sync@example.com',
            last_sync_at: '2026-04-03T00:00:00Z',
            device_name: 'Desktop',
            conflict_count: 0,
            backup_size_bytes: 0,
        })),
        getAuthSession: vi.fn(() => Promise.resolve({
            device_id: 'dev_1',
            uid: 'uid_1',
            email: 'sync@example.com',
            email_verified: true,
        })),
        signUp: vi.fn(() => Promise.resolve({
            device_id: 'dev_1',
            uid: 'uid_1',
            email: 'sync@example.com',
            email_verified: true,
        })),
        signIn: vi.fn(() => Promise.resolve({
            device_id: 'dev_1',
            uid: 'uid_1',
            email: 'sync@example.com',
            email_verified: true,
        })),
        sendPasswordReset: vi.fn(() => Promise.resolve()),
        signOut: vi.fn(() => Promise.resolve()),
        deleteAccount: vi.fn(() => Promise.resolve()),
        listRemoteSyncProfiles: vi.fn(() => Promise.resolve([])),
        previewAttachRemoteSyncProfile: vi.fn(() => Promise.resolve({
            profile_id: 'prof_1',
            profile_name: 'Remote User',
            local_only_media_count: 0,
            remote_only_media_count: 10,
            matched_media_count: 0,
            potential_duplicate_titles: [],
            conflict_count: 0,
        })),
        attachRemoteSyncProfile: vi.fn(() => Promise.resolve({
            sync_status: {
                state: 'connected_clean',
                authenticated: true,
                sync_profile_id: 'prof_1',
                profile_name: 'Remote User',
                account_email: 'sync@example.com',
                last_sync_at: '2026-04-03T00:00:00Z',
                device_name: 'Desktop',
                conflict_count: 0,
                backup_size_bytes: 0,
            },
            safety_backup_path: null,
            published_snapshot_id: 'snap_1',
            lost_race: false,
            remote_changed: false,
        })),
        runSync: vi.fn(() => Promise.resolve({
            sync_status: {
                state: 'connected_clean',
                authenticated: true,
                sync_profile_id: 'prof_1',
                profile_name: 'Remote User',
                account_email: 'sync@example.com',
                last_sync_at: '2026-04-03T00:00:00Z',
                device_name: 'Desktop',
                conflict_count: 0,
                backup_size_bytes: 0,
            },
            safety_backup_path: null,
            published_snapshot_id: 'snap_1',
            lost_race: false,
            remote_changed: false,
        })),
        subscribeSyncProgress: vi.fn(() => Promise.resolve(() => undefined)),
        clearMilestones: vi.fn(),
        deleteMilestone: vi.fn(),
    };
}

export function createMainModalMock() {
    return {
        showInitialSetupPrompt: vi.fn<ShowInitialSetupPrompt>(() => Promise.resolve({ action: 'create_local', profileName: 'new-user' })),
        customAlert: vi.fn(() => Promise.resolve()),
        customConfirm: vi.fn(() => Promise.resolve(false)),
        customPrompt: vi.fn(() => Promise.resolve(null)),
        showLogActivityModal: vi.fn(() => Promise.resolve(false)),
        showAddMediaModal: vi.fn(() => Promise.resolve(null)),
        showImportMergeModal: vi.fn(() => Promise.resolve(null)),
        showJitenSearchModal: vi.fn(() => Promise.resolve(null)),
        showMediaCsvConflictModal: vi.fn(() => Promise.resolve(null)),
        showAddMilestoneModal: vi.fn(() => Promise.resolve(null)),
        showAuthModal: vi.fn<ShowAuthModal>(() => Promise.resolve({
            device_id: 'dev_1',
            uid: 'uid_1',
            email: 'sync@example.com',
            email_verified: true,
        })),
        showSyncEnablementWizard: vi.fn<ShowSyncEnablementWizard>(() => Promise.resolve(null)),
        showSyncAttachPreview: vi.fn(() => Promise.resolve(true)),
        showBlockingStatus: vi.fn(() => ({
            close: vi.fn(),
            setText: vi.fn(),
            setProgress: vi.fn(),
        })),
        showInstalledUpdateModal: vi.fn(() => Promise.resolve()),
        showAvailableUpdateModal: vi.fn(() => Promise.resolve()),
    };
}

export type MainModalMock = ReturnType<typeof createMainModalMock>;

const mainModalMock = createMainModalMock();

export function getMainModalMock(): MainModalMock {
    return mainModalMock;
}

export function createChartJsAutoMock() {
    return {
        default: vi.fn().mockImplementation(() => ({
            destroy: vi.fn(),
            update: vi.fn(),
        })),
    };
}

export function resetMainApiMocks(mockedApi: ApiModule) {
    vi.mocked(mockedApi.initializeUserDb).mockResolvedValue();
    vi.mocked(mockedApi.getUsername).mockResolvedValue('os-user');
    vi.mocked(mockedApi.getStartupError).mockResolvedValue(null);
    vi.mocked(mockedApi.getDatabaseRecoveryPlan).mockResolvedValue(null);
    vi.mocked(mockedApi.applyDatabaseRecovery).mockResolvedValue({ safety_backup_path: '/kechimochi/recovery.zip' });
    vi.mocked(mockedApi.shouldSkipLegacyLocalProfileMigration).mockResolvedValue(false);
    vi.mocked(mockedApi.getSetting).mockImplementation(async (key) => getDefaultSettingValue(key));
    vi.mocked(mockedApi.setSetting).mockResolvedValue();
    vi.mocked(mockedApi.getProfilePicture).mockResolvedValue(null);
    vi.mocked(mockedApi.getLogs).mockResolvedValue([defaultActivitySummary]);
    vi.mocked(mockedApi.getLogsForMedia).mockResolvedValue([]);
    vi.mocked(mockedApi.getAllMedia).mockResolvedValue([]);
    vi.mocked(mockedApi.getTimelineEvents).mockResolvedValue([]);
    vi.mocked(mockedApi.getLibrarySnapshot).mockImplementation((request) => Promise.resolve(defaultLibrarySnapshot(request)));
    vi.mocked(mockedApi.getTimelinePage).mockImplementation((request) => Promise.resolve(defaultTimelinePage(request)));
    vi.mocked(mockedApi.getHeatmap).mockResolvedValue([{ date: '2024-01-01', total_minutes: 10, total_characters: 0 }]);
    vi.mocked(mockedApi.getDashboardSnapshot).mockImplementation(async request => defaultDashboardSnapshot(request));
    vi.mocked(mockedApi.getDashboardRange).mockImplementation(async request => ({
        request_id: request.request_id,
        start_date: request.start_date,
        end_date: request.end_date,
        bucket: request.bucket,
        group_by: request.group_by,
        series: [],
        bucket_totals: [],
        previous_bucket_totals: { bucket: null, total_minutes: 0, total_characters: 0 },
        category_totals: [],
        highlights: [],
    }));
    vi.mocked(mockedApi.getDashboardHeatmapYear).mockImplementation(async request => ({ request_id: request.request_id, year: request.year, days: [] }));
    vi.mocked(mockedApi.getDashboardRecentLogs).mockImplementation(async request => ({ request_id: request.request_id, offset: request.offset, limit: request.limit, total_count: 0, items: [] }));
    vi.mocked(mockedApi.getMilestones).mockResolvedValue([]);
    vi.mocked(mockedApi.getAppVersion).mockResolvedValue('1.0.0');
    vi.mocked(mockedApi.isDesktop).mockReturnValue(true);
    vi.mocked(mockedApi.getLocalHttpApiStatus).mockResolvedValue(defaultLocalHttpApiStatus);
    vi.mocked(mockedApi.saveLocalHttpApiConfig).mockResolvedValue(defaultLocalHttpApiStatus);
    vi.mocked(mockedApi.getSyncStatus).mockResolvedValue({
        state: 'connected_clean',
        authenticated: true,
        sync_profile_id: 'prof_1',
        profile_name: 'Remote User',
        account_email: 'sync@example.com',
        last_sync_at: '2026-04-03T00:00:00Z',
        device_name: 'Desktop',
        conflict_count: 0,
        backup_size_bytes: 0,
    });
    vi.mocked(mockedApi.getAuthSession).mockResolvedValue({
        device_id: 'dev_1',
        uid: 'uid_1',
        email: 'sync@example.com',
        email_verified: true,
    });
    vi.mocked(mockedApi.signUp).mockResolvedValue({
        device_id: 'dev_1',
        uid: 'uid_1',
        email: 'sync@example.com',
        email_verified: true,
    });
    vi.mocked(mockedApi.signIn).mockResolvedValue({
        device_id: 'dev_1',
        uid: 'uid_1',
        email: 'sync@example.com',
        email_verified: true,
    });
    vi.mocked(mockedApi.sendPasswordReset).mockResolvedValue();
    vi.mocked(mockedApi.signOut).mockResolvedValue();
    vi.mocked(mockedApi.deleteAccount).mockResolvedValue();
    vi.mocked(mockedApi.listRemoteSyncProfiles).mockResolvedValue([]);
    vi.mocked(mockedApi.previewAttachRemoteSyncProfile).mockResolvedValue({
        profile_id: 'prof_1',
        profile_name: 'Remote User',
        local_only_media_count: 0,
        remote_only_media_count: 10,
        matched_media_count: 0,
        potential_duplicate_titles: [],
        conflict_count: 0,
    });
    vi.mocked(mockedApi.attachRemoteSyncProfile).mockResolvedValue({
        sync_status: {
            state: 'connected_clean',
            authenticated: true,
            sync_profile_id: 'prof_1',
            profile_name: 'Remote User',
            account_email: 'sync@example.com',
            last_sync_at: '2026-04-03T00:00:00Z',
            device_name: 'Desktop',
            conflict_count: 0,
            backup_size_bytes: 0,
        },
        safety_backup_path: null,
        published_snapshot_id: 'snap_1',
        lost_race: false,
        remote_changed: false,
    });
    vi.mocked(mockedApi.runSync).mockResolvedValue({
        sync_status: {
            state: 'connected_clean',
            authenticated: true,
            sync_profile_id: 'prof_1',
            profile_name: 'Remote User',
            account_email: 'sync@example.com',
            last_sync_at: '2026-04-03T00:00:00Z',
            device_name: 'Desktop',
            conflict_count: 0,
            backup_size_bytes: 0,
        },
        safety_backup_path: null,
        published_snapshot_id: 'snap_1',
        lost_race: false,
        remote_changed: false,
    });
    vi.mocked(mockedApi.subscribeSyncProgress).mockResolvedValue(() => undefined);
    vi.mocked(mockedApi.clearMilestones).mockResolvedValue(undefined);
    vi.mocked(mockedApi.deleteMilestone).mockResolvedValue(undefined);
}

export function resetMainModalMocks(mockedModals: MainModalMock) {
    vi.mocked(mockedModals.showInitialSetupPrompt).mockResolvedValue({ action: 'create_local', profileName: 'new-user' });
    vi.mocked(mockedModals.customAlert).mockResolvedValue();
    vi.mocked(mockedModals.customConfirm).mockResolvedValue(false);
    vi.mocked(mockedModals.customPrompt).mockResolvedValue(null);
    vi.mocked(mockedModals.showLogActivityModal).mockResolvedValue(false);
    vi.mocked(mockedModals.showAddMediaModal).mockResolvedValue(null);
    vi.mocked(mockedModals.showImportMergeModal).mockResolvedValue(null);
    vi.mocked(mockedModals.showJitenSearchModal).mockResolvedValue(null);
    vi.mocked(mockedModals.showMediaCsvConflictModal).mockResolvedValue(null);
    vi.mocked(mockedModals.showAddMilestoneModal).mockResolvedValue(null);
    vi.mocked(mockedModals.showAuthModal).mockResolvedValue({
        device_id: 'dev_1',
        uid: 'uid_1',
        email: 'sync@example.com',
        email_verified: true,
    });
    vi.mocked(mockedModals.showSyncEnablementWizard).mockResolvedValue(null);
    vi.mocked(mockedModals.showSyncAttachPreview).mockResolvedValue(true);
    vi.mocked(mockedModals.showBlockingStatus).mockReturnValue({
        close: vi.fn(),
        setText: vi.fn(),
        setProgress: vi.fn(),
    });
    vi.mocked(mockedModals.showInstalledUpdateModal).mockResolvedValue();
    vi.mocked(mockedModals.showAvailableUpdateModal).mockResolvedValue();
}

export function renderMainAppShell() {
    document.body.innerHTML = `
        <div id="app" data-boot-state="loading">
            <div id="desktop-title-bar"></div>
            <header>
                <div id="nav-user-avatar"></div>
                <img id="nav-user-avatar-image" />
                <span id="nav-user-avatar-fallback"></span>
                <div id="nav-profile-tab-avatar"></div>
                <img id="nav-profile-tab-avatar-image" />
                <span id="nav-profile-tab-avatar-fallback"></span>
                <span id="nav-user-name"></span>
                <div id="dev-build-badge"></div>
                <div id="mobile-build-badge"></div>
                <button id="update-available-badge"></button>
                <button id="nav-sync-status-btn"><span id="nav-sync-status-dot"></span></button>
                <button id="mobile-sync-status-btn"><span id="mobile-sync-status-dot"></span></button>
                <div class="nav-link" data-view="dashboard"></div>
                <div class="nav-link" data-view="media"></div>
                <div class="nav-link" data-view="timeline"></div>
                <div class="nav-link" data-view="profile"></div>
                <button id="win-min"></button>
                <button id="win-max"></button>
                <button id="win-close"></button>
                <button id="btn-add-activity"></button>
            </header>
            <div id="view-container"></div>
            <output id="app-startup-loader" class="app-startup-loader" aria-label="Loading">
                <span class="app-startup-loader__spinner" aria-hidden="true"></span>
            </output>
        </div>
    `;
}

export function setBuildGlobals(
    version: string,
    channel: 'dev' | 'release',
    releaseStage: 'beta' | 'stable',
) {
    const globals = globalThis as Record<string, unknown>;
    globals.__APP_VERSION__ = version;
    globals.__APP_BUILD_CHANNEL__ = channel;
    globals.__APP_RELEASE_STAGE__ = releaseStage;
}

export function stubMainStorage(currentProfile: string | null = 'test-user') {
    const store: Record<string, string> = currentProfile
        ? { [STORAGE_KEYS.CURRENT_PROFILE]: currentProfile }
        : {};

    vi.stubGlobal('localStorage', {
        getItem: vi.fn((key: string) => store[key] || null),
        setItem: vi.fn((key: string, value: string) => {
            store[key] = value;
        }),
        removeItem: vi.fn((key: string) => {
            delete store[key];
        }),
    });

    vi.stubGlobal('sessionStorage', {
        getItem: vi.fn(() => null),
        setItem: vi.fn(() => {}),
    });

    return store;
}

function getDefaultSettingValue(key: string): string | null {
    if (key === SETTING_KEYS.THEME) return 'dark';
    if (key === SETTING_KEYS.PROFILE_NAME) return 'test-user';
    return null;
}
