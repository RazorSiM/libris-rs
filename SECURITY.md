# Security Policy

## Supported Versions

Security updates are applied to the latest release and the `main` branch.

| Version | Supported |
| --- | --- |
| `main` / latest release | Yes |
| Older releases | No |

## Reporting a Vulnerability

Please **do not** open public GitHub issues for security vulnerabilities.

Instead, report vulnerabilities privately through **GitHub Security Advisories** ("Report a vulnerability" in the repository's **Security** tab) or contact the maintainer directly.

Please include:
- Affected component or endpoint (e.g., API auth, OPDS, KoSync, remote cover fetch, Docker image)
- Reproduction steps or proof of concept
- Impact assessment and any suggested remediation

We aim to acknowledge reports within 48 hours and coordinate a fix before public disclosure.

## Scope & Security Model

Libris is designed for self-hosted deployments and enforces:
- Session authentication (PostgreSQL-backed) and scoped App Passwords (OPDS / KoSync / API callers)
- Origin/CSRF protection on cookie-authenticated browser mutations
- SSRF protections on remote metadata/cover downloads (private/loopback/link-local IP blocking, DNS resolution validation, redirect blocking, response size caps)
- Fail-closed production defaults (`APP_KEY` required, localhost CORS origins disabled, `/_docs` disabled)
