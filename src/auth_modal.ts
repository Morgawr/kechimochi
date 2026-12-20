import { sendPasswordReset, signIn, signUp } from './api';
import { escapeHTML } from './html';
import { createCancelableOverlay } from './modal_base';
import type { AuthSession } from './types';

export type AuthModalMode = 'sign_in' | 'sign_up';

export interface AuthModalOptions {
    initialMode?: AuthModalMode;
    initialEmail?: string | null;
    title?: string;
    description?: string;
}

function stringifyAuthError(error: unknown): string {
    if (error instanceof Error) {
        return error.message;
    }
    return String(error);
}

interface AuthModalElements {
    form: HTMLFormElement;
    titleEl: HTMLElement;
    descriptionEl: HTMLElement;
    signInTab: HTMLButtonElement;
    signUpTab: HTMLButtonElement;
    emailInput: HTMLInputElement;
    passwordInput: HTMLInputElement;
    forgotBtn: HTMLButtonElement;
    errorEl: HTMLElement;
    infoEl: HTMLElement;
    cancelBtn: HTMLButtonElement;
    submitBtn: HTMLButtonElement;
}

function buildAuthModalMarkup(initialEmail: string): string {
    return `
        <form id="auth-modal-form" class="modal-content" style="max-width: 440px; width: min(92vw, 440px);" novalidate>
            <h3 id="auth-modal-title" style="margin-bottom: 0.4rem;">Sign in to AichiMochi</h3>
            <p id="auth-modal-description" style="margin: 0; color: var(--text-secondary); font-size: 0.9rem;">
                Sign in with your AichiMochi account to sync your library across devices.
            </p>
            <div style="display: grid; grid-template-columns: 1fr 1fr; gap: 0.5rem; margin-top: 1rem;">
                <button type="button" class="btn btn-primary" id="auth-mode-signin" aria-pressed="true">Sign in</button>
                <button type="button" class="btn btn-ghost" id="auth-mode-signup" aria-pressed="false">Create account</button>
            </div>
            <div style="display: flex; flex-direction: column; gap: 0.85rem; margin-top: 1.15rem;">
                <div>
                    <label for="auth-email-input" style="display: block; margin-bottom: 0.35rem; font-size: 0.85rem; color: var(--text-secondary);">Email</label>
                    <input
                        type="email"
                        id="auth-email-input"
                        value="${escapeHTML(initialEmail)}"
                        autocomplete="email"
                        placeholder="you@example.com"
                        style="width: 100%; border: 1px solid var(--border-color); background: var(--bg-dark); color: var(--text-primary); padding: 0.55rem 0.7rem; border-radius: var(--radius-sm);"
                        required
                    />
                </div>
                <div>
                    <label for="auth-password-input" style="display: block; margin-bottom: 0.35rem; font-size: 0.85rem; color: var(--text-secondary);">Password</label>
                    <input
                        type="password"
                        id="auth-password-input"
                        autocomplete="current-password"
                        placeholder="Enter your password"
                        style="width: 100%; border: 1px solid var(--border-color); background: var(--bg-dark); color: var(--text-primary); padding: 0.55rem 0.7rem; border-radius: var(--radius-sm);"
                        required
                    />
                </div>
            </div>
            <div style="display: flex; justify-content: flex-end; margin-top: 0.5rem;">
                <button
                    type="button"
                    class="btn btn-ghost"
                    id="auth-forgot-password"
                    style="padding: 0.2rem 0.4rem; font-size: 0.82rem;"
                >Forgot password?</button>
            </div>
            <p
                id="auth-modal-error"
                role="alert"
                style="display: none; margin: 0.75rem 0 0; font-size: 0.86rem; color: var(--danger); white-space: pre-wrap; overflow-wrap: anywhere;"
            ></p>
            <p
                id="auth-modal-info"
                role="status"
                style="display: none; margin: 0.75rem 0 0; font-size: 0.86rem; color: var(--success); white-space: pre-wrap; overflow-wrap: anywhere;"
            ></p>
            <div style="display: flex; justify-content: flex-end; gap: 0.75rem; margin-top: 1.4rem;">
                <button type="button" class="btn btn-ghost" id="auth-cancel">Cancel</button>
                <button type="submit" class="btn btn-primary" id="auth-submit">Sign in</button>
            </div>
        </form>
    `;
}

function queryAuthModalElements(overlay: HTMLDivElement): AuthModalElements {
    return {
        form: overlay.querySelector<HTMLFormElement>('#auth-modal-form')!,
        titleEl: overlay.querySelector<HTMLElement>('#auth-modal-title')!,
        descriptionEl: overlay.querySelector<HTMLElement>('#auth-modal-description')!,
        signInTab: overlay.querySelector<HTMLButtonElement>('#auth-mode-signin')!,
        signUpTab: overlay.querySelector<HTMLButtonElement>('#auth-mode-signup')!,
        emailInput: overlay.querySelector<HTMLInputElement>('#auth-email-input')!,
        passwordInput: overlay.querySelector<HTMLInputElement>('#auth-password-input')!,
        forgotBtn: overlay.querySelector<HTMLButtonElement>('#auth-forgot-password')!,
        errorEl: overlay.querySelector<HTMLElement>('#auth-modal-error')!,
        infoEl: overlay.querySelector<HTMLElement>('#auth-modal-info')!,
        cancelBtn: overlay.querySelector<HTMLButtonElement>('#auth-cancel')!,
        submitBtn: overlay.querySelector<HTMLButtonElement>('#auth-submit')!,
    };
}

function setBannerMessage(el: HTMLElement, message: string | null): void {
    el.textContent = message ?? '';
    el.style.display = message ? 'block' : 'none';
}

export async function showAuthModal(options: AuthModalOptions = {}): Promise<AuthSession | null> {
    return new Promise((resolve) => {
        let isSubmitting = false;
        const { overlay, cleanup, dismiss } = createCancelableOverlay(
            () => resolve(null),
            // Closing mid-request would leave Rust holding a session the UI never saw.
            { closeOnEscape: true, canDismiss: () => !isSubmitting },
        );

        overlay.innerHTML = buildAuthModalMarkup(options.initialEmail?.trim() || '');
        const els = queryAuthModalElements(overlay);
        let mode: AuthModalMode = options.initialMode ?? 'sign_in';

        const clearMessages = () => {
            setBannerMessage(els.errorEl, null);
            setBannerMessage(els.infoEl, null);
        };

        const applyMode = (nextMode: AuthModalMode) => {
            mode = nextMode;
            const isSignIn = mode === 'sign_in';
            els.titleEl.textContent = options.title
                ?? (isSignIn ? 'Sign in to AichiMochi' : 'Create AichiMochi account');
            els.descriptionEl.textContent = options.description
                ?? (isSignIn
                    ? 'Sign in with your AichiMochi account to sync your library across devices.'
                    : 'Create an AichiMochi account to sync your library across devices.');
            els.signInTab.className = isSignIn ? 'btn btn-primary' : 'btn btn-ghost';
            els.signInTab.setAttribute('aria-pressed', String(isSignIn));
            els.signUpTab.className = isSignIn ? 'btn btn-ghost' : 'btn btn-primary';
            els.signUpTab.setAttribute('aria-pressed', String(!isSignIn));
            const autocompleteValue = isSignIn ? 'current-password' : 'new-password';
            els.passwordInput.setAttribute('autocomplete', autocompleteValue);
            els.forgotBtn.style.display = isSignIn ? '' : 'none';
            els.submitBtn.textContent = isSignIn ? 'Sign in' : 'Create account';
            clearMessages();
        };

        const setSubmitting = (submitting: boolean, label?: string) => {
            isSubmitting = submitting;
            els.submitBtn.disabled = submitting;
            els.forgotBtn.disabled = submitting;
            els.signInTab.disabled = submitting;
            els.signUpTab.disabled = submitting;
            els.cancelBtn.disabled = submitting;
            els.emailInput.disabled = submitting;
            els.passwordInput.disabled = submitting;
            if (label) {
                els.submitBtn.textContent = label;
            } else {
                els.submitBtn.textContent = mode === 'sign_in' ? 'Sign in' : 'Create account';
            }
        };

        els.signInTab.addEventListener('click', () => {
            if (!isSubmitting) applyMode('sign_in');
        });
        els.signUpTab.addEventListener('click', () => {
            if (!isSubmitting) applyMode('sign_up');
        });
        els.cancelBtn.addEventListener('click', () => {
            if (!isSubmitting) dismiss();
        });

        els.forgotBtn.addEventListener('click', async () => {
            if (isSubmitting) return;
            clearMessages();
            const email = els.emailInput.value.trim();
            if (!email) {
                setBannerMessage(els.errorEl, 'Enter your email address first to reset your password.');
                els.emailInput.focus();
                return;
            }
            setSubmitting(true, 'Sending...');
            try {
                await sendPasswordReset(email);
                setBannerMessage(els.infoEl, `Password reset email sent to ${email}.`);
            } catch (error) {
                setBannerMessage(els.errorEl, stringifyAuthError(error));
            } finally {
                setSubmitting(false);
            }
        });

        els.form.addEventListener('submit', async (event) => {
            event.preventDefault();
            if (isSubmitting) return;
            clearMessages();

            const email = els.emailInput.value.trim();
            const password = els.passwordInput.value;
            if (!email) {
                setBannerMessage(els.errorEl, 'Please enter your email address.');
                els.emailInput.focus();
                return;
            }
            if (!password) {
                setBannerMessage(els.errorEl, 'Please enter your password.');
                els.passwordInput.focus();
                return;
            }

            setSubmitting(true, mode === 'sign_in' ? 'Signing in...' : 'Creating account...');
            try {
                const session = mode === 'sign_in'
                    ? await signIn(email, password)
                    : await signUp(email, password);
                cleanup();
                resolve(session);
            } catch (error) {
                setBannerMessage(els.errorEl, stringifyAuthError(error));
                setSubmitting(false);
            }
        });

        applyMode(mode);
        if (els.emailInput.value) {
            els.passwordInput.focus();
        } else {
            els.emailInput.focus();
        }
    });
}
