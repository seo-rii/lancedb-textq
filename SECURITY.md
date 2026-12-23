# Security policy

[Home](README.md) · **English** · [한국어](SECURITY.ko.md)

## Report a security issue privately

Contact the maintainer by email using the address on [@seo-rii's GitHub profile](https://github.com/seo-rii). Sign in to GitHub if the public email field is hidden. Please use a subject such as `[lancedb-textq] Private security report` and leave sensitive details out of the subject line.

Keep the report out of public issues, discussions and pull requests. Include the affected commit or version, deployment type, expected access boundary, observed behavior and impact. A minimal example using synthetic data and a configuration with placeholder keys is helpful. Remove real tokens, bucket names, document contents and identifying log entries before sharing.

If you cannot reach the maintainer privately, open a [contact request](https://github.com/seo-rii/lancedb-textq/issues/new) asking for a private channel. Leave out the issue details.

## Running a private deployment

- Restrict access to the service and its backing storage. Direct access to plaintext data or to both encrypted data and its storage key bypasses HTTP permissions.
- Keep administrator and subject-specific reader keys in trusted services. A reader key grants the same access to every holder. Replace exposed keys on every replica.
- Use HTTPS for remote traffic and terminate TLS at a trusted reverse proxy. Configure request limits and redact credentials and payloads in proxy and application logs.
- `/health` and `/ready` need no key and reveal only whether the process and its storage respond. `/metrics` needs the administrator key. Metrics and access logs contain route templates instead of index names, queries or IDs. Error logs can include details from the storage engine, so restrict access to them.
- Index only fields you are willing to return together. Deletions hide documents from search. Historical table versions and backups can retain the contents. [Remove old versions](docs/operations.md#removing-old-versions) when the contents must go, and check object versioning, soft deletion and backups separately.
- Restrict Redis network access and use `rediss://` where available. TextQ encrypts shared result pages, but plaintext connections can expose Redis credentials. Grant access only to the required key prefix (`textq:v1:*`) and commands (`GETRANGE` and `SET`, plus connection setup). Old results can remain in the caches until expiration.

## Encryption boundaries

TextQ writes plaintext LanceDB objects by default. [Storage encryption](docs/operations.md#encryption-at-rest) protects object contents, including documents, postings, transactions and manifests. Paths (including table and index names), sizes, object metadata and access timing remain visible. Authenticated encryption does not prevent deletion or rollback to an older valid snapshot. Keep independent backups and restrict storage writes.

Redis values always use authenticated encryption. TextQ derives cache keys from the dedicated cache secret when configured, otherwise from the storage key or, as a final fallback, the HTTP administrator key. Use separate random secrets for each role. Keep them outside the repository and database. Exclude secrets from logs, support bundles and reports. Protect process memory, the local result cache, temporary spill files, disks, logs and network traffic separately.

TextQ has no key escrow. Losing a storage key makes the corresponding encrypted data and backups unreadable. Test recovery with a protected copy of the key and the complete database, including `.textq-storage-v1`.

See [operations](docs/operations.md) for key rotation, storage permissions, backups and recovery. For ordinary bug reports, use the [contribution guide](CONTRIBUTING.md).
