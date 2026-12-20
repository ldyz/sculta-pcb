#!/usr/bin/env python3
"""Create a new EasyEDA Pro .eprj (SQLite) database from a JSON spec.

usage: easyeda_export.py <schema.sql> <spec.json> <out.eprj>
The spec has one key "tables": {table_name: [{col: value, ...}, ...]}.
"""
import json
import os
import sqlite3
import sys


def main() -> int:
    schema_path, spec_path, out_path = sys.argv[1:4]
    with open(spec_path, "r", encoding="utf-8") as f:
        spec = json.load(f)
    if os.path.exists(out_path):
        os.remove(out_path)
    con = sqlite3.connect(out_path)
    with open(schema_path, "r", encoding="utf-8") as f:
        con.executescript(f.read())
    for table, rows in spec.get("tables", {}).items():
        if not rows:
            continue
        cols = list(rows[0].keys())
        qcols = ",".join('"%s"' % c.replace('"', '""') for c in cols)
        qs = ",".join("?" for _ in cols)
        sql = 'INSERT INTO "%s" (%s) VALUES (%s)' % (table.replace('"', '""'), qcols, qs)
        for row in rows:
            con.execute(sql, [row.get(c) for c in cols])
    con.commit()
    con.execute("VACUUM")
    con.close()
    print("wrote %s" % out_path)
    return 0


if __name__ == "__main__":
    sys.exit(main())
