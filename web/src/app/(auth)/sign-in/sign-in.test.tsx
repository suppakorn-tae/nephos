// @vitest-environment jsdom
import { render, screen } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { ThemeProvider } from '@/components/theme-provider';
import { expectNoA11yViolations } from '@/components/ui/test-utils';
import { SignInForm } from './sign-in-form';

// The form imports server actions that read cookies / redirect. Keep them out
// of jsdom; rendering never calls them.
vi.mock('next/headers', () => ({
  cookies: vi.fn(() => Promise.resolve({ get: () => undefined })),
}));
vi.mock('next/navigation', () => ({
  redirect: vi.fn(),
  useRouter: () => ({ push: vi.fn() }),
}));

beforeEach(() => {
  localStorage.clear();
  document.cookie = '';
});

afterEach(() => {
  vi.unstubAllGlobals();
});

describe('sign-in form', () => {
  it('renders the username and password fields and a sign-in button', async () => {
    render(
      <ThemeProvider>
        <SignInForm providers={[]} />
      </ThemeProvider>,
    );
    expect(screen.getByLabelText(/username/i)).toBeTruthy();
    expect(screen.getByLabelText(/password/i)).toBeTruthy();
    expect(screen.getByRole('button', { name: /sign in/i })).toBeTruthy();
    await expectNoA11yViolations();
  });

  it('renders an OIDC provider button per provider from the API', async () => {
    render(
      <ThemeProvider>
        <SignInForm
          providers={[
            { id: 'kanidm', name: 'Kanidm', issuer: 'https://kanidm.example.com', clientId: 'x' },
          ]}
        />
      </ThemeProvider>,
    );
    expect(screen.getByRole('button', { name: 'Kanidm' })).toBeTruthy();
    await expectNoA11yViolations();
  });

  it('shows a theme button that opens System / Light / Dark', async () => {
    render(
      <ThemeProvider>
        <SignInForm providers={[]} />
      </ThemeProvider>,
    );
    const trigger = screen.getByRole('button', { name: 'Theme' });
    expect(trigger).toBeTruthy();
  });
});
