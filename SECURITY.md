# Security policy

[Home](README.md) · **English** · [한국어](SECURITY.ko.md)

## Report a security issue privately

Contact the maintainer by email using the address on [@seo-rii's GitHub profile](https://github.com/seo-rii). Sign in to GitHub if the public email field is hidden. Please use a subject such as `[lancedb-textq] Private security report` and leave sensitive details out of the subject line.

Keep the report out of public issues, discussions and pull requests. Include the affected commit or version, deployment type, expected access boundary, observed behavior and impact. A minimal example using synthetic data and a configuration with placeholder keys is helpful. Remove real tokens, bucket names, document contents and identifying log entries before sharing.

If you cannot reach the maintainer privately, open a [contact request](https://github.com/seo-rii/lancedb-textq/issues/new) asking for a private channel. Leave out the issue details.

## Running a private deployment

- Restrict access to the service and its backing storage. Clients with direct access to the database can bypass TextQ's HTTP permissions.
- Keep administrator and subject-specific reader keys in trusted services. A reader key grants the same access to every holder. Replace exposed keys on every replica.
- Use HTTPS for remote traffic and terminate TLS at a trusted reverse proxy. Configure request limits and redact credentials and payloads in proxy and application logs.
- Index only fields you are willing to return together. Deletions hide documents from search. Historical table versions and backups can retain the contents.

See [operations](docs/operations.md) for key rotation, storage permissions, backups and recovery. For ordinary bug reports, use the [contribution guide](CONTRIBUTING.md).
