# Security policy

## Reporting a vulnerability

Please report security problems privately via **[GitHub's private vulnerability reporting](https://github.com/Sparkz400/loose-ends/security/advisories/new)**, not in a public issue.

Include what you found, how to reproduce it, and which version you used. You should get an answer within a week.

## What counts

loose-ends runs `git`, `tar` and, when asked, `cargo`, `npm` and `dotnet` inside the repos it scans. It moves folders to the trash. Issues we especially want to hear about:

- anything that deletes or moves data it shouldn't, such as tracked files, files outside build folders, or anything permanently
- a repo's content or config making a **scan** run code (scans should only read)
- archives that don't contain what the check claims

## Known limits

The dependency check is documented as running project tooling: `.NET` evaluates the project files, and Cargo and npm read the repo's config. Only use it on repos you trust. This is expected behaviour, not a vulnerability.
