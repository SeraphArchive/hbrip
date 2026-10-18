from __future__ import annotations
import pathlib, sqlite3


class Ledger:
    def __init__(self, db_path):
        self.con = sqlite3.connect(db_path, timeout=30)
        self.con.execute("PRAGMA busy_timeout=30000")
        self.con.execute("CREATE TABLE IF NOT EXISTS done(bundle TEXT PRIMARY KEY, size INT, mtime REAL, status TEXT, nfiles INT)")
        self.con.commit()

    def _key(self, p):
        p = pathlib.Path(p)
        st = p.stat()
        return str(p), st.st_size, st.st_mtime

    def is_done(self, p):
        path, size, mtime = self._key(p)
        r = self.con.execute("SELECT size,mtime,status FROM done WHERE bundle=?", (path,)).fetchone()
        return bool(r and r[0] == size and abs(r[1] - mtime) < 1e-6 and r[2] == "done")

    def mark_done(self, p, files, status="done"):
        path, size, mtime = self._key(p)
        self.con.execute("INSERT OR REPLACE INTO done VALUES(?,?,?,?,?)",
                         (path, size, mtime, status, len(list(files))))
        self.con.commit()

    def mark_failed(self, p, _err):
        path, size, mtime = self._key(p)
        self.con.execute("INSERT OR REPLACE INTO done VALUES(?,?,?,?,?)",
                         (path, size, mtime, "failed", 0))
        self.con.commit()

    def record(self, p, status, nfiles):
        """Record a worker's result. Lets the parent process be the sole writer
        (workers return results instead of opening their own connection), so
        concurrent extraction never produces 'database is locked'."""
        path, size, mtime = self._key(p)
        self.con.execute("INSERT OR REPLACE INTO done VALUES(?,?,?,?,?)",
                         (path, size, mtime, status, int(nfiles)))
        self.con.commit()

    def close(self):
        self.con.close()
