import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import * as api from '../../src/api';
import { showAuthModal } from '../../src/auth_modal';
import { buildAuthSession } from '../sync-fixtures';

vi.mock('../../src/api', () => ({
    signIn: vi.fn(),
    signUp: vi.fn(),
    sendPasswordReset: vi.fn(),
}));

describe('modals/auth.ts', () => {
    beforeEach(() => {
        document.body.innerHTML = '';
        vi.clearAllMocks();
        vi.useFakeTimers();
    });

    afterEach(() => {
        vi.runAllTimers();
        vi.useRealTimers();
    });

    it('signs in with email and password, disables submit while pending, and resolves the session', async () => {
        const expectedSession = buildAuthSession({ email: 'reader@example.com' });
        let resolveSignIn!: (session: typeof expectedSession) => void;
        vi.mocked(api.signIn).mockImplementationOnce(
            () => new Promise((resolve) => {
                resolveSignIn = resolve;
            }),
        );

        const promise = showAuthModal();

        const emailInput = document.querySelector<HTMLInputElement>('#auth-email-input')!;
        const passwordInput = document.querySelector<HTMLInputElement>('#auth-password-input')!;
        const submitBtn = document.querySelector<HTMLButtonElement>('#auth-submit')!;
        const form = document.querySelector<HTMLFormElement>('#auth-modal-form')!;

        emailInput.value = '  reader@example.com  ';
        passwordInput.value = 'correct-horse-battery';
        form.dispatchEvent(new Event('submit', { bubbles: true, cancelable: true }));

        expect(submitBtn.disabled).toBe(true);
        expect(api.signIn).toHaveBeenCalledWith('reader@example.com', 'correct-horse-battery');

        resolveSignIn(expectedSession);
        await expect(promise).resolves.toEqual(expectedSession);

        vi.advanceTimersByTime(300);
        expect(document.querySelector('.modal-overlay')).toBeNull();
    });

    it('ignores Escape and backdrop clicks while a request is in flight, then allows them again', async () => {
        const expectedSession = buildAuthSession({ email: 'reader@example.com' });
        let resolveSignIn!: (session: typeof expectedSession) => void;
        vi.mocked(api.signIn).mockImplementationOnce(
            () => new Promise((resolve) => {
                resolveSignIn = resolve;
            }),
        );

        const promise = showAuthModal();
        const overlay = document.querySelector<HTMLElement>('.modal-overlay')!;
        document.querySelector<HTMLInputElement>('#auth-email-input')!.value = 'reader@example.com';
        document.querySelector<HTMLInputElement>('#auth-password-input')!.value = 'correct-horse-battery';
        document.querySelector<HTMLFormElement>('#auth-modal-form')!
            .dispatchEvent(new Event('submit', { bubbles: true, cancelable: true }));

        const clickBackdrop = () => {
            overlay.dispatchEvent(new Event('pointerdown', { bubbles: true }));
            overlay.dispatchEvent(new MouseEvent('click', { bubbles: true }));
        };
        globalThis.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true }));
        clickBackdrop();
        expect(document.querySelector('#auth-modal-form')).not.toBeNull();

        resolveSignIn(expectedSession);
        await expect(promise).resolves.toEqual(expectedSession);
    });

    it('allows a backdrop click to close the modal after a refused one mid-request', async () => {
        let rejectSignIn!: (error: Error) => void;
        vi.mocked(api.signIn).mockImplementationOnce(
            () => new Promise((_resolve, reject) => {
                rejectSignIn = reject;
            }),
        );

        const promise = showAuthModal();
        const overlay = document.querySelector<HTMLElement>('.modal-overlay')!;
        const clickBackdrop = () => {
            overlay.dispatchEvent(new Event('pointerdown', { bubbles: true }));
            overlay.dispatchEvent(new MouseEvent('click', { bubbles: true }));
        };
        document.querySelector<HTMLInputElement>('#auth-email-input')!.value = 'reader@example.com';
        document.querySelector<HTMLInputElement>('#auth-password-input')!.value = 'wrong-password';
        document.querySelector<HTMLFormElement>('#auth-modal-form')!
            .dispatchEvent(new Event('submit', { bubbles: true, cancelable: true }));

        clickBackdrop();
        expect(document.querySelector('#auth-modal-form')).not.toBeNull();

        rejectSignIn(new Error('The email address or password is incorrect.'));
        await vi.waitFor(() => {
            expect(document.querySelector<HTMLButtonElement>('#auth-submit')!.disabled).toBe(false);
        });
        clickBackdrop();
        await expect(promise).resolves.toBeNull();
    });

    it('still closes on Escape when nothing is in flight', async () => {
        const promise = showAuthModal();
        globalThis.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true }));
        await expect(promise).resolves.toBeNull();
    });

    it('displays inline error when sign-in fails and re-enables submission', async () => {
        vi.mocked(api.signIn).mockRejectedValueOnce(new Error('Incorrect email or password.'));

        const promise = showAuthModal();

        const emailInput = document.querySelector<HTMLInputElement>('#auth-email-input')!;
        const passwordInput = document.querySelector<HTMLInputElement>('#auth-password-input')!;
        const submitBtn = document.querySelector<HTMLButtonElement>('#auth-submit')!;
        const errorEl = document.querySelector<HTMLElement>('#auth-modal-error')!;
        const form = document.querySelector<HTMLFormElement>('#auth-modal-form')!;

        emailInput.value = 'reader@example.com';
        passwordInput.value = 'wrong-password';
        form.dispatchEvent(new Event('submit', { bubbles: true, cancelable: true }));

        await vi.waitFor(() => expect(errorEl.textContent).toBe('Incorrect email or password.'));
        expect(errorEl.style.display).toBe('block');
        expect(submitBtn.disabled).toBe(false);

        (document.querySelector('#auth-cancel') as HTMLButtonElement).click();
        await expect(promise).resolves.toBeNull();
    });

    it('toggles to Create account mode and calls signUp', async () => {
        const expectedSession = buildAuthSession({ email: 'new@example.com' });
        vi.mocked(api.signUp).mockResolvedValueOnce(expectedSession);

        const promise = showAuthModal();

        const signUpTab = document.querySelector<HTMLButtonElement>('#auth-mode-signup')!;
        const forgotBtn = document.querySelector<HTMLButtonElement>('#auth-forgot-password')!;
        const submitBtn = document.querySelector<HTMLButtonElement>('#auth-submit')!;

        signUpTab.click();

        expect(signUpTab.getAttribute('aria-pressed')).toBe('true');
        expect(forgotBtn.style.display).toBe('none');
        expect(submitBtn.textContent).toBe('Create account');

        document.querySelector<HTMLInputElement>('#auth-email-input')!.value = 'new@example.com';
        document.querySelector<HTMLInputElement>('#auth-password-input')!.value = 'brand-new-pass';
        document.querySelector<HTMLFormElement>('#auth-modal-form')!.dispatchEvent(
            new Event('submit', { bubbles: true, cancelable: true }),
        );

        await expect(promise).resolves.toEqual(expectedSession);
        expect(api.signUp).toHaveBeenCalledWith('new@example.com', 'brand-new-pass');
    });

    it('handles Forgot password? validation and calls sendPasswordReset', async () => {
        vi.mocked(api.sendPasswordReset).mockResolvedValueOnce();

        const promise = showAuthModal();

        const emailInput = document.querySelector<HTMLInputElement>('#auth-email-input')!;
        const forgotBtn = document.querySelector<HTMLButtonElement>('#auth-forgot-password')!;
        const errorEl = document.querySelector<HTMLElement>('#auth-modal-error')!;
        const infoEl = document.querySelector<HTMLElement>('#auth-modal-info')!;

        // Clicking without an email shows inline validation error
        forgotBtn.click();
        expect(errorEl.textContent).toContain('Enter your email address first');
        expect(api.sendPasswordReset).not.toHaveBeenCalled();

        // With an email, calls sendPasswordReset and shows confirmation
        emailInput.value = 'reset@example.com';
        forgotBtn.click();

        await vi.waitFor(() => expect(api.sendPasswordReset).toHaveBeenCalledWith('reset@example.com'));
        await vi.waitFor(() => expect(infoEl.textContent).toContain('Password reset email sent to reset@example.com'));
        expect(errorEl.textContent).toBe('');

        (document.querySelector('#auth-cancel') as HTMLButtonElement).click();
        await expect(promise).resolves.toBeNull();
    });
});
