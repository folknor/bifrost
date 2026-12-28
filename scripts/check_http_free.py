"""Fail if a socket-protocol crate or the sync engine reaches the HTTP stack.

bifrost-smtp and bifrost-imap speak SMTP, LMTP, IMAP and ManageSieve over
their own sockets. The account plumbing they share with the HTTP clients
(credentials, token sources, bandwidth budgets, the transport error) lives in
bifrost-net-core so they need no HTTP or WebSocket implementation. imap's default
`dav` feature composes CardDAV and CalDAV, which are HTTP, so imap is checked
with default features off. bifrost-sync uses net-core for bandwidth controls.

Each shape is resolved on its own (`cargo tree -p`), over normal edges only,
so neither a sibling member nor a dev-dependency can enable a feature that
pulls the stack in. The IMAP DAV and JMAP WebSocket controls must see
each of the straumr crates they exercise.

Prints "http-free ok" on success; anything else is a failure.
"""

import subprocess
import sys

HTTP = {"straumr-http", "straumr-http-core", "straumr-proxy"}
WEB = HTTP | {"straumr-ws"}
FORBIDDEN = WEB | {"reqwest", "hyper", "hyper-util", "h2", "tokio-websockets"}

# Each control names the stack it must see. A legacy dependency can
# never satisfy the control for its replacement.
SHAPES = [
    ("bifrost-net-core, all features", ["-p", "bifrost-net-core", "--all-features"], None),
    ("bifrost-smtp, all features", ["-p", "bifrost-smtp", "--all-features"], None),
    ("bifrost-imap, no default features", ["-p", "bifrost-imap", "--no-default-features"], None),
    ("bifrost-sync, all features", ["-p", "bifrost-sync", "--all-features"], None),
    ("bifrost-imap with dav (control)", ["-p", "bifrost-imap"], HTTP),
    ("bifrost-jmap with websockets (control)", ["-p", "bifrost-jmap", "--features", "websockets"], WEB),
]


def reachable(args):
    # brokkr runs this on a read-only file system, so cargo fails when it has to
    # download a crate or update Cargo.lock. Its stderr is left to pass through,
    # because it is what names that cause.
    out = subprocess.run(
        ["cargo", "tree", "-e", "normal", "--target", "all", "--prefix", "none", "-f", "{p}", *args],
        check=True,
        stdout=subprocess.PIPE,
        text=True,
    ).stdout
    return {line.split()[0] for line in out.splitlines() if line.strip()}


def main():
    failed = False
    for label, args, expected in SHAPES:
        found = reachable(args) & FORBIDDEN
        if expected and expected - found:
            print(f"{label}: control missing {sorted(expected - found)}")
            failed = True
        elif not expected and found:
            print(f"{label}: reaches {sorted(found)}")
            failed = True
    if failed:
        return 1
    print("http-free ok")
    return 0


if __name__ == "__main__":
    sys.exit(main())
