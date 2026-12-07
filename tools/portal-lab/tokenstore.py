"""REFERENCE MODEL (python) of the Shadowless-owned restore-token store; the Rust Core port must match these tests.
Atomic (tmp+fsync+rename+dir fsync), mode 0600 in a 0700 dir, validated on load, previous token kept as .bak."""
import os, re, tempfile
TOKEN_RE = re.compile(r"^[A-Za-z0-9_\-]{8,256}$")
def valid(t): return bool(t) and bool(TOKEN_RE.match(t))
def save(path, token, _crash_after_tmp=False):
    if not valid(token): raise ValueError("invalid token")
    d = os.path.dirname(path); os.makedirs(d, mode=0o700, exist_ok=True); os.chmod(d, 0o700)
    if os.path.exists(path):
        try: os.replace(path, path + ".bak") if False else _copy(path, path + ".bak")
        except OSError: pass
    fd, tmp = tempfile.mkstemp(prefix=".tok.", dir=d); os.fchmod(fd, 0o600)
    with os.fdopen(fd, "w") as f: f.write(token); f.flush(); os.fsync(f.fileno())
    if _crash_after_tmp: return tmp           # simulated kill -9 between write and rename
    os.replace(tmp, path)
    dfd = os.open(d, os.O_DIRECTORY); os.fsync(dfd); os.close(dfd)
def _copy(src, dst):
    s = open(src).read()
    if not valid(s.strip()): return           # never overwrite a good .bak with a corrupt file
    fd, tmp = tempfile.mkstemp(prefix=".bak.", dir=os.path.dirname(dst)); os.fchmod(fd, 0o600)
    with os.fdopen(fd, "w") as f: f.write(s); f.flush(); os.fsync(f.fileno())
    os.replace(tmp, dst)
def load(path):
    for p in (path, path + ".bak"):
        try:
            t = open(p).read().strip()
            if valid(t): return t
        except OSError: pass
    return None
def adopt_from_gsr(gsr_file, path):
    """GSR writes its token non-atomically (fopen "wb", mode 0644 under umask). After each GSR start, copy a VALID token into our store."""
    try: t = open(gsr_file).read().strip()
    except OSError: return False
    if valid(t) and t != load(path): save(path, t); return True
    return valid(t)
