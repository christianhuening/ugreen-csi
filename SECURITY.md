# Reporting a security problem

Please do not write about a security problem in a public issue. Report it privately on GitHub:

**[Report a vulnerability](https://github.com/christianhuening/ugreen-csi/security/advisories/new)**

You need a GitHub account. Only you and the maintainer of this project can read the report. If GitHub does not
show you the form, open an [issue](https://github.com/christianhuening/ugreen-csi/issues) that says only that
you want to report a security problem, without any details, and wait for an answer.

Helpful are

- the version, which is the tag of the container image, for example `0.1.0-test.12`,
- what somebody can do with the problem, and what they need for it,
- the steps that show it.

Never send `kubernetes-secret.yaml`, the files in the agent's directory `tls`, or data from your volumes.

There is no promise about how fast an answer comes. A correction appears in a new version. Published versions
never change.

[docs/security.md](docs/security.md) describes what protects the volumes. The limits and risks that it names are
known. A way around them that it does not name is worth a report.
