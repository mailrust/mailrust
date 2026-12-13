# Security policy

mailrust stores mailbox passwords and reads people's mail, so we treat security reports first.

## Reporting a vulnerability

- Email **support@mailrust.com** with the subject "Security", or use GitHub's private vulnerability reporting on this repository.
- Include the version (`mailrust version`), the steps to reproduce and what an attacker gains.
- Please do not open public issues, pull requests or posts about it until a fix is released.

We answer within 72 hours, tell you what we found, and credit you in the release notes if you wish.

## Supported versions

Security fixes go into the latest release. mailrust updates itself in place (`mailrust update`), so please stay on the latest version.

## Scope

In scope: the mailrust program and its web interface, the installer, the release packages, and mailrust.com.

Out of scope: problems that need an already compromised server or administrator account, denial of service by traffic volume, and findings from automated scanners without a working proof.

## How mailrust protects data

- Mailbox passwords and keys are encrypted at rest with a master key kept apart from the database.
- Server certificates are verified strictly, or pinned by fingerprint for self-signed servers.
- Email content runs in a sandboxed frame with scripts disabled; the page forbids inline scripts.
- Sign-in supports passkeys, two-factor codes and single sign-on.
- Release packages are signed, and the updater checks the signature before it replaces the program.
