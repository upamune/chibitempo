# Security policy

**English** · [日本語](SECURITY.ja.md)

## Report a vulnerability

Email the maintainer privately using the contact address on [@upamune’s GitHub profile](https://github.com/upamune).
Use “chibitempo security report” in the subject. Please keep details out of public issues, pull requests,
and discussions until a fix or mitigation is available.

Include the affected server and SDK versions, the operating system, how you deploy the service, the
impact, and a minimal reproduction using synthetic data. Remove credentials, real job payloads, and
private URLs from logs. A database or token file is never required for a report.

## Supported versions

Security fixes target the latest stable [server release](https://github.com/upamune/chibitempo/releases/latest)
and [npm SDK](https://www.npmjs.com/package/chibitempo). Their release cycles are independent.
Older versions and development builds have no separate maintenance branch.

## Operating a server

Keep the listener on loopback, enable authentication, and use a token file. Treat callers who can
start shell jobs as trusted operators. Review [server access controls](docs/operations.md#security)
and [shell input restrictions](sdk/typescript/README.md#shell-security) before deploying.
