# Security

Please report vulnerabilities privately through **Security → Report a vulnerability** on GitHub, not in a public issue.

UMTwallpaper opens media files you choose. Videos are parsed by Windows Media Foundation, other formats by the
memory-safe `image` crate with size and memory limits. It has no network access and needs no administrator rights.
Only the latest release receives fixes.
