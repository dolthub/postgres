#!/usr/bin/env python3
#
# Copyright 2026 Dolthub, Inc.
#
# Licensed under the Apache License, Version 2.0 (the "License");
# you may not use this file except in compliance with the License.
# You may obtain a copy of the License at
#
#     http://www.apache.org/licenses/LICENSE-2.0
#
# Unless required by applicable law or agreed to in writing, software
# distributed under the License is distributed on an "AS IS" BASIS,
# WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
# See the License for the specific language governing permissions and
# limitations under the License.
#
"""results.py [--checks | --bats | --cargo] <log> <results.json> [--incomplete], or results.py --not-run <results.json>:
reads the log `meson test` writes, or with --checks the lines of checks.sh, with --bats the TAP output of
`bats --tap`, or with --cargo the output of `cargo test`, and records each test's result as ok, fail, or skip. A
meson test that runs pg_regress is recorded once per pg_regress test, under `<meson test>:<pg_regress test>`, every
other meson test once under its meson name (`<suite>/<test>`), a check under `checks:<check>`, a bats test under
`bats:<test>`, and a cargo test under `<test binary>:<test>`. A pg_regress test whose every difference from one of its
expected files is an order its statement leaves undefined passes, as Postgres' regression chapter's "Row Ordering
Differences" says: rows with no ORDER BY, rows tied under one, and the rows a LIMIT or OFFSET cuts from a tied run, as
Doltgrust's regression runner decides them. So does a difference only in the plan the planner chose for an EXPLAIN,
since the fork's planner costs its own storage. Each meson test, bats run, and test binary is marked
complete when it ran to its end (a failed meson test that printed no pg_regress results never did), so a comparison
can tell a test the branch removed from one a crash or a timeout never reached; --incomplete marks the whole run as
stopped before its end. --not-run records a run whose tree, by pgfork/targets.sh, builds no server, so its suites
were never meant to run. The setup suite's steps are left out."""

import difflib
import glob
import json
import os
import re
import sys
import xml.etree.ElementTree as ElementTree

from pglast import ast, enums, parse_sql, parser

# The alternative expected outputs record.py records for the core regression suite: stock Postgres' own output of a
# test when its deciding tables hold their rows in the order the fork reads them.
ALTERNATIVES = os.path.join(os.path.dirname(os.path.abspath(__file__)), "alternatives")
# A pg_regress status line: `ok 12   + boolean   34 ms` or `not ok 12 - boolean   34 ms`, as pg_regress.c prints it.
STATUS = re.compile(r"^\s*(not )?ok\s+\d+\s+[-+]\s+(\S+)\s+\d+ ms\s*$")
# The TAP plan pg_regress prints after its last test.
PLAN = re.compile(r"^\s*1\.\.\d+\s*$")
# The line `cargo test` prints before running a test binary, and the binary's name in it, without its hash.
RUNNING = re.compile(r"^\s*Running .*\(.*?([^/\\]+?)(?:-[0-9a-f]{16})?(?:\.exe)?\)\s*$")
# A cargo test's result line: `test name ... ok`, `... FAILED`, or `... ignored`, with an optional reason.
CARGO_STATUS = re.compile(r"^test (\S+) \.\.\. (ok|FAILED|ignored)\b")
# The result each cargo status stands for.
CARGO_RESULTS = {"ok": "ok", "FAILED": "fail", "ignored": "skip"}
# The summary `cargo test` prints after a test binary's last test.
CARGO_SUMMARY = re.compile(r"^test result: ")
# A bats TAP result line, `ok 3 name` or `not ok 3 name`, with an optional directive after `#` that isn't part of the
# test's name: `# skip reason` for a skipped test, or bats' `# timeout after 120s` for a failed one.
BATS_STATUS = re.compile(r"^(not )?ok \d+ (.*?)(?:\s+# (.*))?$")
# Meson's results for a test that ran: everything else (FAIL, TIMEOUT, ERROR, UNEXPECTEDPASS) is a failure.
RESULTS = {"OK": "ok", "EXPECTEDFAIL": "ok", "SKIP": "skip"}


def cargo(log):
    """Returns the tests and the completed test binaries of a `cargo test` output, a test that ran twice keeping its
    later result."""
    tests, complete, binary = {}, {}, None
    with open(log, encoding="utf-8", errors="replace") as f:
        for line in f:
            running, status = RUNNING.match(line), CARGO_STATUS.match(line)
            if running:
                binary = running.group(1)
                complete[binary] = False
            elif binary and status:
                tests[f"{binary}:{status.group(1)}"] = CARGO_RESULTS[status.group(2)]
            elif binary and CARGO_SUMMARY.match(line):
                complete[binary] = True
    return tests, complete


def bats(log):
    """Returns the tests of a `bats --tap` output, and the run as complete when it printed every test its plan names."""
    tests, planned = {}, None
    with open(log, encoding="utf-8", errors="replace") as f:
        for line in f:
            status = BATS_STATUS.match(line.rstrip("\n"))
            if planned is None and PLAN.match(line):
                planned = int(line.strip()[3:])
            elif status:
                skipped = (status.group(3) or "").lower().startswith("skip")
                tests[f"bats:{status.group(2)}"] = "skip" if skipped else "fail" if status.group(1) else "ok"
    return tests, {"bats": planned is not None and len(tests) >= planned}


def checks(log):
    """Returns the checks of a checks.sh output, which ran to its end when it wrote it."""
    with open(log, encoding="utf-8") as f:
        lines = [line.split() for line in f if line.strip()]
    return {f"checks:{name}": status for name, status in lines}, {"checks": True}


# The header pg_regress writes above each test's diff in regression.diffs, naming the expected and the results file.
DIFF_HEADER = re.compile(r"^diff (?:--strip-trailing-cr )?-U3 (\S+) (\S+)$")
# psql's count of a table's rows, as `(3 rows)`.
ROW_COUNT = re.compile(r"^\(\d+ rows?\)$")
# The end of a COPY that reads its data from the script that follows it.
COPY_FROM = re.compile(r"\bfrom\s+stdin\b.*;\s*$|^\s*\\copy\b.*\bfrom\s+(?:stdin|pstdin)\b", re.IGNORECASE)
# A COPY to psql's output, its source, and its options.
COPY_TO = re.compile(r"^\s*copy\s+(.*?)\s+to\s+stdout\b(.*?);?\s*$", re.IGNORECASE | re.DOTALL)
# An option of a COPY to psql's output that is on unless it is followed by a false value.
COPY_OPTION = r"\b{}\b(?!\s*(?:=\s*)?(?:false|off|0)\b)"

# The orders a statement returns its rows in, as Doltgrust's harness decides them: `ANY` when Postgres returns them in
# no defined order, `DEFINED` for the one order of a statement that defines it, and `(keys, cut_start, cut_end)` for
# rows sorted by keys, each run of rows with equal keys in no defined order. A cut start or end means the first or last
# run may hold any of the tied rows, as an OFFSET or LIMIT that cuts the run picks. A key is the output column at an
# index, or `(name, index)`: the one output column of a name, or when no output column has the name, the column at an
# index whose expression is the key, as Postgres looks up a bare name in ORDER BY.
ANY, DEFINED = "any", "defined"

# The parentheses EXPLAIN adds to a plan node's line: its costs, its estimated and actual rows, and its loops.
PLAN_COSTS = re.compile(r"\s*\((?:cost=|actual |rows=|never executed)[^()]*\)")

# The names EXPLAIN gives plan nodes (explain.c's pname, and a custom scan's start), each of which may follow a
# `Parallel`, `Async`, `Partial`, or `Finalize` and starts a node's line in a text plan.
PLAN_NODES = (
    "Aggregate", "Append", "Bitmap Heap Scan", "Bitmap Index Scan", "BitmapAnd", "BitmapOr", "CTE Scan", "Custom Scan",
    "Delete", "Foreign Delete", "Foreign Insert", "Foreign Scan", "Foreign Update", "Function Scan", "Gather",
    "Gather Merge", "Group", "GroupAggregate", "Hash", "HashAggregate", "HashSetOp", "Incremental Sort",
    "Index Only Scan", "Index Scan", "Insert", "Limit", "LockRows", "Materialize", "Memoize", "Merge", "Merge Append",
    "MixedAggregate", "Named Tuplestore Scan", "Nested Loop", "ProjectSet", "Recursive Union", "Result", "Sample Scan",
    "Seq Scan", "SetOp", "Sort", "Subquery Scan", "Table Function Scan", "Tid Range Scan", "Tid Scan", "Unique",
    "Update", "Values Scan", "WindowAgg", "WorkTable Scan")
PLAN_NODE = re.compile(r"(?:(?:Parallel|Async|Partial|Finalize) )*(?:" + "|".join(map(re.escape, PLAN_NODES))
                       + r")(?:$|[ (])")

# The rows a plan node returned when EXPLAIN ran its statement.
ACTUAL_ROWS = re.compile(r"actual rows=([^ )]+)")

# A function a script creates, with its body between dollar quotes; an EXPLAIN in a text; a format other than text in
# an EXPLAIN's options; and a body's EXECUTE of its own argument, as `explain_filter` runs the EXPLAIN it is given.
PLAN_FUNCTION = re.compile(r"\bcreate\s+(?:or\s+replace\s+)?function\s+(?:\w+\.)?(\w+)\s*\(.*?\$(\w*)\$(.*?)\$\2\$",
                           re.IGNORECASE | re.DOTALL)
PLAN_TEXT = re.compile(r"\bexplain\b", re.IGNORECASE)
PLAN_FORMAT = re.compile(r"\bformat\s*'*\s*(?:json|xml|yaml)\b", re.IGNORECASE)
EXECUTE_ARGUMENT = re.compile(r"\bexecute\s+\$\d+", re.IGNORECASE)

# The NOTICEs that functions of the regression tests raise once per row they read, each in a `notices` check: f_leak's,
# snoop's, and tattle's, a PL/pgSQL loop's rows, test_encoding's lines, and merge's row triggers, whose rows fire their
# BEFORE triggers and then their AFTER triggers in one order.
F_LEAK = ("notices", r"^NOTICE:  f_leak => ")
SNOOPED = ("notices", r"^NOTICE:  snooped value: ")
TATTLED = ("notices", r"^NOTICE:  x = \d+, y = \d+$")
RAISED_ROWS = ("notices", r"^NOTICE:  \d+$")
ENCODINGS = ("notices", r"^NOTICE:  (EUC_\w+|LATIN1|UTF8) ")
ROW_TRIGGERS = ("notices", r"^NOTICE:  (?P<phase>BEFORE|AFTER) (INSERT|UPDATE|DELETE) ROW trigger row: (?P<key>.*)$")
BLEATS = ("notices", r"^NOTICE:  bleat -?\d+$")

# The rows of test_setup's int8_tbl, which the regression tests read in no defined order.
INT8_TBL = [("123", "456"), ("123", "4567890123456789"), ("4567890123456789", "123"),
            ("4567890123456789", "4567890123456789"), ("4567890123456789", "-4567890123456789")]

# The units of tests whose valid outputs are more than Postgres' expected output shows, as Doltgrust's regression
# runner lists them: by test and statement, how a received table with the expected table's columns and number of rows
# is checked. `some_of` takes different ones of every row Postgres returns for the statement without its LIMIT,
# recorded at the same point of its test, as LIMIT without ORDER BY picks any of them; `joined` takes a `bytea` value
# that is these values, in hex, in any order with the delimiter between them, as `string_agg` without ORDER BY joins
# them; `lines` takes the expected rows but for the order of the lines of each value, as a crosstab of `string_agg`
# values joined by newlines without ORDER BY shows them; `notices` takes the lines a pattern matches, the NOTICEs a
# statement raises once per row it reads, in any order within each run of them, as `noticed` checks; and `elements`
# takes a column's values as an aggregate without ORDER BY builds them, the same elements in any order (or, given a
# list, as many different ones of it as Postgres' value holds), as `gathered` checks; and `cursor` takes the fetches
# from a cursor over rows in no defined order, its rows (each time its DECLARE comes, the rows its query has then, and
# how many of them it returns) taken in one order, as `Cursors` checks; `either` takes a column whose value compares
# results in no defined order, so that any of its listed values is right, every other value equal; and `outputs` takes
# any of its listed outputs, each what stock Postgres prints under another order of the rows, for a value the order
# chooses that the fork's order doesn't fix from run to run, so no recording can.
EXCEPTIONS = [
    ("with", "WITH t AS (\n    UPDATE y SET a = a * 100 RETURNING *\n)\nSELECT * FROM t LIMIT 10;",
     ("some_of", ["1100", "1200", "1300", "1400", "1500", "4200", "0", "-100", "-200", "-300", "-400", "-500", "-600",
                  "-700", "-800", "-900", "-1000", "0", "-100", "-200", "-300", "-400"])),
    ("aggregates", "select string_agg(v, '') from bytea_test_table;", ("joined", ["ff", "aa"], "")),
    ("aggregates", "select string_agg(v, NULL) from bytea_test_table;", ("joined", ["ff", "aa"], "")),
    ("aggregates", "select string_agg(v, decode('ee', 'hex')) from bytea_test_table;", ("joined", ["ff", "aa"], "ee")),
    ("psql_crosstab", "SELECT v, h, string_agg(c, E'\\n') FROM ctv_data GROUP BY v, h ORDER BY 1,2,3\n"
     " \\crosstabview 1 2 3", ("lines",)),
    ("psql_crosstab", "SELECT v,h, string_agg(c, E'\\n') AS c, row_number() OVER(ORDER BY h) AS r\n"
     "FROM ctv_data GROUP BY v, h ORDER BY 1,3,2\n \\crosstabview v h c r", ("lines",)),
    ("psql_crosstab", "SELECT v, h, string_agg(c, E'\\n') AS c, row_number() OVER(ORDER BY h DESC) AS r\n"
     "FROM ctv_data GROUP BY v, h ORDER BY 1,3,2\n \\crosstabview v h c r", ("lines",)),
    ("psql_crosstab", "SELECT v,h, string_agg(c, E'\\n') AS c, row_number() OVER(ORDER BY h NULLS LAST) AS r\n"
     "FROM ctv_data GROUP BY v, h ORDER BY 1,3,2\n \\crosstabview v h c r", ("lines",)),
    ("psql_crosstab", "SELECT v,h, string_agg(i::text, E'\\n') AS i FROM ctv_data\nGROUP BY v, h ORDER BY h,v\n"
     " \\crosstabview v h i", ("lines",)),
    ("psql_crosstab", "SELECT v,h,string_agg(i::text, E'\\n'), string_agg(c, E'\\n')\n"
     "FROM ctv_data GROUP BY v, h ORDER BY h,v\n \\crosstabview 2 1 4", ("lines",)),
    ("psql_crosstab", "SELECT v,h, string_agg(i::text, E'\\n') AS i, string_agg(c, E'\\n') AS c\n"
     "FROM ctv_data GROUP BY v, h ORDER BY h,v\n \\crosstabview 1 \"h\" 4", ("lines",)),
    ("rowsecurity", "SELECT * FROM t1 WHERE f_leak(b);", F_LEAK),
    ("rowsecurity", "SELECT * FROM part_document WHERE f_leak(dtitle) ORDER BY did;", F_LEAK),
    ("rowsecurity", "SELECT * FROM part_document_satire WHERE f_leak(dtitle) ORDER BY did;", F_LEAK),
    ("rowsecurity", "UPDATE t1 SET b = b WHERE f_leak(b) RETURNING *;", F_LEAK),
    ("rowsecurity", "UPDATE t1 SET b = b WHERE f_leak(b) RETURNING tableoid::regclass, *, t1;", F_LEAK),
    ("rowsecurity", "DELETE FROM t1 WHERE f_leak(b) RETURNING tableoid::regclass, *, t1;", F_LEAK),
    ("rowsecurity", "SELECT * FROM bv1 WHERE f_leak(b);", F_LEAK),
    ("rowsecurity", "SELECT * FROM z1 WHERE f_leak(b);", F_LEAK),
    ("rowsecurity", "SELECT * FROM rls_view;", F_LEAK),
    ("rowsecurity", "SELECT * FROM x1 WHERE f_leak(b) ORDER BY a ASC;", F_LEAK),
    ("rowsecurity", "UPDATE x1 SET b = b || '_updt' WHERE f_leak(b) RETURNING *;", F_LEAK),
    ("rowsecurity", "DELETE FROM x1 WHERE f_leak(b) RETURNING *;", F_LEAK),
    ("rowsecurity", "SELECT * FROM y2 WHERE f_leak(b);", F_LEAK),
    ("rowsecurity", "SELECT * FROM y2 JOIN test_qual_pushdown ON (b = abc) WHERE f_leak(b);", F_LEAK),
    ("rowsecurity", "WITH cte1 AS MATERIALIZED (SELECT * FROM t1 WHERE f_leak(b)) SELECT * FROM cte1;", F_LEAK),
    ("select_views", "SELECT * FROM my_credit_card_normal WHERE f_leak(cnum);", F_LEAK),
    ("merge", "MERGE INTO target t\nUSING source AS s\nON t.tid = s.sid\nWHEN MATCHED AND t.balance > s.delta THEN\n"
     "\tUPDATE SET balance = t.balance - s.delta\nWHEN MATCHED THEN\n\tDELETE\nWHEN NOT MATCHED THEN\n"
     "\tINSERT VALUES (s.sid, s.delta);", ROW_TRIGGERS),
    ("merge", "MERGE INTO target t\nUSING source AS s\nON t.tid = s.sid\nWHEN MATCHED AND t.balance > s.delta THEN\n"
     "    UPDATE SET balance = t.balance - s.delta\nWHEN MATCHED THEN\n\tUPDATE SET balance = 0\n"
     "WHEN NOT MATCHED THEN\n    INSERT VALUES (s.sid, s.delta)\nWHEN NOT MATCHED BY SOURCE AND tid = 1 THEN\n"
     "\tUPDATE SET balance = 0\nWHEN NOT MATCHED BY SOURCE THEN\n\tDELETE\nRETURNING merge_action(), old, new, t.*;",
     ROW_TRIGGERS),
    ("merge", "DO $$\nDECLARE\n  result integer;\nBEGIN\nMERGE INTO target t\nUSING source AS s\nON t.tid = s.sid\n"
     "WHEN MATCHED AND s.sid = 3 THEN UPDATE SET balance = t.balance + s.delta\nWHEN MATCHED THEN DELETE\n"
     "WHEN NOT MATCHED THEN INSERT VALUES (sid, delta);\nIF FOUND THEN\n  RAISE NOTICE 'Found';\nELSE\n"
     "  RAISE NOTICE 'Not found';\nEND IF;\nGET DIAGNOSTICS result := ROW_COUNT;\n"
     "RAISE NOTICE 'ROW_COUNT = %', result;\nEND;\n$$;", ROW_TRIGGERS),
    ("merge", "MERGE INTO target t1\nUSING target t2\nON t1.tid = t2.tid\nWHEN MATCHED THEN\n"
     "\tUPDATE SET balance = t1.balance + t2.balance\nWHEN NOT MATCHED THEN\n\tINSERT VALUES (t2.tid, t2.balance);",
     ROW_TRIGGERS),
    ("plancache", "select cachebug();", RAISED_ROWS),
    ("encoding", "SELECT COUNT(test_encoding(encoding, description, input)) > 0\nFROM encoding_tests;", ENCODINGS),
    ("updatable_views", "SELECT * FROM rw_view1 WHERE snoop(person);", SNOOPED),
    ("updatable_views", "UPDATE rw_view1 SET person=person WHERE snoop(person);", SNOOPED),
    ("updatable_views", "DELETE FROM rw_view1 WHERE NOT snoop(person);", SNOOPED),
    ("updatable_views", "MERGE INTO rw_view1 t\n"
     "  USING (VALUES ('Tom'), ('Dick'), ('Harry')) AS v(person) ON t.person = v.person\n"
     "  WHEN MATCHED AND snoop(t.person) THEN UPDATE SET person = v.person;", SNOOPED),
    ("updatable_views", "SELECT * FROM rw_view2 WHERE snoop(person);", SNOOPED),
    ("updatable_views", "UPDATE rw_view2 SET person=person WHERE snoop(person);", SNOOPED),
    ("updatable_views", "DELETE FROM rw_view2 WHERE NOT snoop(person);", SNOOPED),
    ("updatable_views", "MERGE INTO rw_view2 t\n"
     "  USING (VALUES ('Tom'), ('Dick'), ('Harry')) AS v(person) ON t.person = v.person\n"
     "  WHEN MATCHED AND snoop(t.person) THEN UPDATE SET person = v.person;", SNOOPED),
    ("updatable_views", "DELETE FROM v1 WHERE snoop(a) AND leakproof(a); "
     "-- should not delete everything, just where a>5",
     SNOOPED),
    ("subselect", "select * from\n  (select tattle(3, ten) as v, count(*) from tenk1 where unique1 < 3 group by 1) ss\n"
     "  where ss.v;", TATTLED),
    ("polymorphism", "select f3, myaggp05a(f1) from t group by f3 order by f3;",
     ("elements", "array", "myaggp05a", (), None)),
    ("polymorphism", "select f3, myaggp10a(f1) from t group by f3 order by f3;",
     ("elements", "array", "myaggp10a", (), None)),
    ("polymorphism", "select f3, myaggp10b(f1) from t group by f3 order by f3;",
     ("elements", "array", "myaggp10b", (), None)),
    ("polymorphism", "select f3, myaggp20a(f1) from t group by f3 order by f3;",
     ("elements", "array", "myaggp20a", (), None)),
    ("polymorphism", "select f3, myaggp20b(f1) from t group by f3 order by f3;",
     ("elements", "array", "myaggp20b", (), None)),
    ("polymorphism", "select f3, myaggn05a(f1) from t group by f3 order by f3;",
     ("elements", "array", "myaggn05a", (), None)),
    ("polymorphism", "select f3, myaggn05b(f1) from t group by f3 order by f3;",
     ("elements", "array", "myaggn05b", (), None)),
    ("polymorphism", "select f3, myaggn10a(f1) from t group by f3 order by f3;",
     ("elements", "array", "myaggn10a", (), None)),
    ("polymorphism", "select f1, sql_if(f1 > 0, bleat(f1), bleat(f1 + 1)) from int4_tbl;", BLEATS),
    ("polymorphism", "select build_group(q1,3) from int8_tbl;",
     ("elements", "array", "build_group", (), ["123", "123", "4567890123456789", "4567890123456789",
                                              "4567890123456789"])),
    ("json", "SELECT json_object_agg(name, type) FROM foo;", ("elements", "json", "json_object_agg", (), None)),
    ("json", "SELECT json_build_object('turbines',"
     "json_object_agg(serial_num,json_build_object('name',name,'type',type)))\nFROM foo;",
     ("elements", "json", "json_build_object", ("turbines",), None)),
    ("xml", "SELECT xmlelement(name employees, xmlagg(xmlelement(name name, name))) FROM emp;",
     ("elements", "xml", "xmlelement", (), None)),
    ("limit", "declare c1 cursor for select * from int8_tbl limit 10;", ("cursor", "c1", [(INT8_TBL, 5)])),
    ("limit", "declare c2 cursor for select * from int8_tbl limit 3;", ("cursor", "c2", [(INT8_TBL, 3)])),
    ("limit", "declare c3 cursor for select * from int8_tbl offset 3;", ("cursor", "c3", [(INT8_TBL, 2)])),
    ("limit", "declare c5 cursor for select * from int8_tbl order by q1 fetch first 2 rows with ties;",
     ("cursor", "c5", [(INT8_TBL[:2], 2)])),
    ("gin", "  lateral execute_text_query_heap($$select string_agg((i, j)::text, ' ') from t_gin_test_tbl where $$ "
     "|| query) res_heap;", ("either", "match", ["t", "f"])),
    ("transactions", "DECLARE ok CURSOR FOR SELECT * FROM int8_tbl;", ("cursor", "ok", [(INT8_TBL, 5)])),
    ("subselect", "SELECT * FROM (SELECT DISTINCT a FROM pdt) s WHERE a *= ROW(1.0)::t_rec;",
     ("outputs", [["   a   ", "-------", " (1.0)", "(1 row)", ""]])),
    ("subselect", "SELECT * FROM (SELECT a FROM u1 UNION SELECT a FROM u2) s\nWHERE a *= ROW(1.0)::t_rec;",
     ("outputs", [["   a   ", "-------", " (1.0)", "(1 row)", ""]])),
    ("subselect", "SELECT * FROM (SELECT a FROM u1 INTERSECT SELECT a FROM u2) s\nWHERE a *= ROW(1.0)::t_rec;",
     ("outputs", [["   a   ", "-------", " (1.0)", "(1 row)", ""]])),
    ("subselect", "SELECT * FROM (SELECT a FROM u1 INTERSECT ALL SELECT a FROM u2) s\nWHERE a *= ROW(1.0)::t_rec;",
     ("outputs", [["   a   ", "-------", " (1.0)", "(1 row)", ""]])),
    ("subselect", "SELECT * FROM (\n  (SELECT a FROM u1 UNION SELECT a FROM u2)\n  UNION ALL\n  SELECT a FROM u2\n) s\n"
     "WHERE a *= ROW(1.0)::t_rec;", ("outputs", [["   a   ", "-------", " (1.0)", " (1.0)", "(2 rows)", ""]])),
]


def star(target):
    """Returns whether a target is `*` or a table's `*`."""
    return isinstance(target.val, ast.ColumnRef) and isinstance(target.val.fields[-1], ast.A_Star)


def key(node, targets):
    """Returns the output column a sort key names: by position, by output name, or by being the expression of a target
    before any `*` target; None when it names none."""
    column = None
    for i, target in enumerate(targets):
        if star(target):
            break
        if target.val == node:
            column = i
            break
    if isinstance(node, ast.A_Const):
        position = None if node.isnull or not isinstance(node.val, ast.Integer) else node.val.ival
        return position - 1 if position and position > 0 else None
    if isinstance(node, ast.ColumnRef) and len(node.fields) == 1 and isinstance(node.fields[0], ast.String):
        return (node.fields[0].sval, column)
    return column


def select_order(select):
    """Returns the order of a SELECT's rows: `ANY` without ORDER BY at its top level, sorted when every sort key names
    an output column, and otherwise `DEFINED`, since rows tied on a key that is not output can't be told apart from
    rows out of order."""
    if not select.sortClause:
        return ANY
    targets = select.targetList or () if select.op == enums.SetOperation.SETOP_NONE else ()
    keys = [key(sort.node, targets) if isinstance(sort, ast.SortBy) else None for sort in select.sortClause]
    if None in keys:
        return DEFINED
    count = select.limitCount
    limited = count is not None and not (isinstance(count, ast.A_Const) and count.isnull)
    return (keys, select.limitOffset is not None,
            limited and select.limitOption != enums.LimitOption.LIMIT_OPTION_WITH_TIES)


def statement_order(stmt):
    """Returns the order of a statement's rows: a SELECT's, `ANY` for an INSERT, UPDATE, DELETE, or MERGE with
    RETURNING, and `DEFINED` for any other statement."""
    if isinstance(stmt, ast.SelectStmt):
        return select_order(stmt)
    returning = isinstance(stmt, (ast.InsertStmt, ast.UpdateStmt, ast.DeleteStmt, ast.MergeStmt))
    return ANY if returning and stmt.returningList else DEFINED


class Statements:
    """Reads a script's units in order, remembering the order of the rows of each declared cursor and prepared
    statement."""

    def __init__(self):
        self.cursors, self.prepared = {}, {}

    def order(self, script):
        """Returns the order of the rows of a unit, the script psql read before its output, which is `DEFINED` unless
        one statement ends on the unit's last line, psql read no command there, and that statement returns rows in
        another order. A unit that copies to psql's output in no defined order returns `copy_order`'s order."""
        lines = ["" if line.lstrip().startswith("\\") else line for line in script]
        text = "\n".join(lines)
        last = len(text) - len(lines[-1]) if lines else 0
        try:
            parts = parser.split(text, with_parser=False, only_slices=True)
        except Exception:
            parts = [slice(0, len(text))]
        ending = []
        for part in parts:
            try:
                stmts = parse_sql(text[part])
            except Exception:
                stmts = ()
            for raw in stmts:
                if isinstance(raw.stmt, ast.DeclareCursorStmt):
                    self.cursors[raw.stmt.portalname] = statement_order(raw.stmt.query)
                elif isinstance(raw.stmt, ast.PrepareStmt):
                    self.prepared[raw.stmt.name] = statement_order(raw.stmt.query)
            if part.stop > last:
                ending.append((text[part], stmts))
        if script and script[-1].lstrip().startswith("\\copy"):
            copy = COPY_TO.match(script[-1].lstrip()[1:])
            return copy_order(copy) if copy else DEFINED
        if not script or script[-1].lstrip().startswith("\\") or len(ending) != 1:
            return DEFINED
        source, stmts = ending[0]
        copy = COPY_TO.match("\n".join(line for line in source.split("\n") if not line.lstrip().startswith("--")))
        if copy:
            return copy_order(copy)
        if len(stmts) != 1:
            return DEFINED
        stmt = stmts[0].stmt
        if isinstance(stmt, ast.FetchStmt) and not stmt.ismove:
            order = self.cursors.get(stmt.portalname, DEFINED)
            return (order[0], True, True) if isinstance(order, tuple) else order
        if isinstance(stmt, ast.ExecuteStmt):
            return self.prepared.get(stmt.name, DEFINED)
        return statement_order(stmt)


def copy_order(copy):
    """Returns how a COPY to psql's output orders its lines: `("copy", csv, header, array)`, in no defined order after
    a CSV header and inside a JSON array's brackets, when it copies a table or a query with no defined order, and
    otherwise `DEFINED`. Its options are read from its text, so that a format the parser doesn't know yet still
    counts."""
    source, options = copy.group(1).strip(), copy.group(2)
    if not source.startswith("("):
        source = re.sub(r"\(.*\)\s*$", "", source, flags=re.DOTALL)
    try:
        stmts = parse_sql(f"copy {source} to stdout")
    except Exception:
        return DEFINED
    stmt = stmts[0].stmt
    if stmt.query is not None and statement_order(stmt.query) != ANY:
        return DEFINED
    csv = re.search(r"\bcsv\b", options, re.IGNORECASE)
    header = bool(csv) and bool(re.search(COPY_OPTION.format("header"), options, re.IGNORECASE))
    array = bool(re.search(COPY_OPTION.format("force_array"), options, re.IGNORECASE))
    return ("copy", bool(csv), header, array)


def copied(order, expected, received):
    """Returns whether a COPY's received lines are its expected lines in another order, a JSON array's rows each
    keeping its own text after the comma or space before it, and a CSV header first; a CSV value over several lines
    keeps the order defined, since its lines can't be told apart from rows."""
    _, csv, header, array = order
    fixed = (1 if header else 0) + (1 if array else 0)
    if len(expected) != len(received) or expected[:fixed] != received[:fixed]:
        return False
    if array and (expected[-1:] != received[-1:] or len(expected) < 2):
        return False
    rows = lambda lines: sorted(line[1:] if array else line for line in lines[fixed:len(lines) - (1 if array else 0)])
    if csv and any(line.count('"') % 2 for line in expected):
        return False
    return rows(expected) == rows(received)


def row_count(line):
    """Returns whether a line is psql's count of a table's rows."""
    return bool(ROW_COUNT.match(line))


def continues(separator, line):
    """Returns whether a row's line ends with a value that continues on the next line, which psql marks with a `+` in
    place of the space before a column's `|` or at the end of the last column's width."""
    if len(line) == len(separator) and line.endswith("+"):
        return True
    return any(p > 0 and line[p - 1:p + 1] == "+|" for p, c in enumerate(separator) if c == "+")


def separates(line):
    """Returns whether a line is the separator psql draws under a table's column names."""
    return all(part and set(part) == {"-"} for part in line.split("+"))


def table(lines):
    """Returns an output's lines through the table header's separator, the lines of each row, and its lines from the
    row count on, or None when it holds no table."""
    separator = next((i for i, line in enumerate(lines) if separates(line)), None)
    if not separator:
        return None
    count = next((i for i in range(separator + 1, len(lines)) if row_count(lines[i])), None)
    if count is None:
        return None
    rows, row = [], []
    for line in lines[separator + 1:count]:
        row.append(line)
        if not continues(lines[separator], line):
            rows.append(row)
            row = []
    return None if row else (lines[:separator + 1], rows, lines[count:])


def cells(head, rows):
    """Returns each row's lines and the text of its values, split at the columns of a table's head, whose last line is
    the separator under the column names; a row's values are empty when a line has no `|` where a column ends. A
    value's text leaves out the last place of its column, where psql marks a value that continues on the next line."""
    separator = head[-1]
    ends = [i for i, c in enumerate(separator) if c == "+"]
    result = []
    for lines in rows:
        values = [[] for _ in range(len(ends) + 1)]
        if any(line[end:end + 1] != "|" for line in lines for end in ends):
            result.append((lines, []))
            continue
        for line in lines:
            for value, start, end in zip(values, [0] + [end + 1 for end in ends], ends + [len(separator)]):
                value.append(line[start:end - 1].strip())
        result.append((lines, ["\n".join(parts) for parts in values]))
    return result


def columns(keys, names):
    """Returns the output columns that sort keys name among a result's column names, or None when one names no single
    column."""
    found = []
    for k in keys:
        if isinstance(k, tuple):
            name, expression = k
            count = names.count(name)
            k = expression if count == 0 else names.index(name) if count == 1 else None
        if k is None or k >= len(names):
            return None
        found.append(k)
    return found


def valid(order, expected, received):
    """Returns whether two outputs in psql's aligned format hold the same table but for an order of its rows that a
    statement's order allows, each row keeping the lines that continue its values."""
    mine, theirs = table(expected), table(received)
    if not mine or not theirs or mine[0] != theirs[0] or mine[2] != theirs[2] or len(mine[1]) != len(theirs[1]):
        return False
    head = mine[0]
    rows, other = cells(head, mine[1]), cells(head, theirs[1])
    names = cells(head, [[head[-2]]])[0][1] if all(values for _, values in rows + other) else []
    if order == ANY:
        return sorted(lines for lines, _ in rows) == sorted(lines for lines, _ in other)
    keys = columns(order[0], names) if isinstance(order, tuple) else None
    if keys is None:
        return False
    _, cut_start, cut_end = order
    start = 0
    while start < len(rows):
        end = start + 1
        while end < len(rows) and all(rows[end][1][k] == rows[start][1][k] for k in keys):
            end += 1
        if (cut_start and start == 0) or (cut_end and end == len(rows)):
            if any(values[k] != rows[start][1][k] for _, values in other[start:end] for k in keys):
                return False
        elif sorted(lines for lines, _ in rows[start:end]) != sorted(lines for lines, _ in other[start:end]):
            return False
        start = end
    return True


def joined(text, values, delimiter):
    """Returns whether a text is the values in some order with the delimiter between them."""
    for i, value in enumerate(values):
        rest = values[:i] + values[i + 1:]
        if text.startswith(value):
            after = text[len(value):]
            if not rest and not after or rest and after.startswith(delimiter) and joined(
                    after[len(delimiter):], rest, delimiter):
                return True
    return False


def noticed(pattern, order, expected, received):
    """Returns whether two outputs differ only in the order of the lines a pattern matches within each run of them, the
    rest equal or in an order the statement allows. The matched lines keep their places, each run (consecutive matched
    lines of one `phase` group) holds the same lines, and the rows a `key` group names keep one order across runs, as a
    statement's BEFORE and AFTER row triggers fire for its rows in one order."""
    match = re.compile(pattern).match
    mine = [i for i, line in enumerate(expected) if match(line)]
    if mine != [i for i, line in enumerate(received) if match(line)]:
        return False
    rest = lambda lines: [line for i, line in enumerate(lines) if i not in set(mine)]
    if rest(expected) != rest(received) and not valid(order, rest(expected), rest(received)):
        return False
    group = lambda line, name: match(line).groupdict().get(name)
    runs = []
    for i in mine:
        if runs and runs[-1][-1] == i - 1 and group(expected[i], "phase") == group(expected[i - 1], "phase"):
            runs[-1].append(i)
        else:
            runs.append([i])
    before = set()
    for run in runs:
        lines = [received[i] for i in run]
        if sorted(lines) != sorted(expected[i] for i in run):
            return False
        keys = [group(line, "key") for line in lines]
        if any(group(line, "phase") != group(expected[run[0]], "phase") for line in lines):
            return False
        pairs = [(earlier, later) for j, later in enumerate(keys) for earlier in keys[:j]
                 if None not in (earlier, later) and earlier != later]
        if any((later, earlier) in before for earlier, later in pairs):
            return False
        before.update(pairs)
    return True


def array_elements(text):
    """Returns the top-level elements of an array's text output, each as it is written, or None when the text isn't
    one."""
    if not (text.startswith("{") and text.endswith("}")):
        return None
    found, element, depth, quoted, escaped = [], "", 0, False, False
    for c in text[1:-1]:
        if escaped:
            escaped = False
        elif c == "\\" and quoted:
            escaped = True
        elif c == '"':
            quoted = not quoted
        elif not quoted and c in "{}":
            depth += 1 if c == "{" else -1
        elif not quoted and depth == 0 and c == ",":
            found.append(element)
            element = ""
            continue
        element += c
    return None if quoted or depth else found + [element] if text != "{}" else []


def json_end(text, at):
    """Returns where the JSON value starting at an index of a text ends, and for an object or array the spans of its
    members (an object's as `(key, start, end)` with the key's raw text, an array's elements with key None), or None
    when the text there isn't one."""
    if at >= len(text):
        return None
    if text[at] == '"':
        escaped = False
        for i in range(at + 1, len(text)):
            if escaped:
                escaped = False
            elif text[i] == "\\":
                escaped = True
            elif text[i] == '"':
                return i + 1, None
        return None
    if text[at] not in "{[":
        end = at
        while end < len(text) and text[end] not in ",]} \t\n":
            end += 1
        return (end, None) if end > at else None
    close, members, i = "}" if text[at] == "{" else "]", [], at + 1
    while True:
        while i < len(text) and text[i] in " \t\n":
            i += 1
        if i < len(text) and text[i] == close and not members:
            return i + 1, members
        start, key = i, None
        if close == "}":
            found = json_end(text, i)
            if not found or text[i] != '"':
                return None
            key, i = text[i:found[0]], found[0]
            while i < len(text) and text[i] in " \t\n:":
                i += 1
        found = json_end(text, i)
        if not found:
            return None
        members.append((key, start, found[0]))
        i = found[0]
        while i < len(text) and text[i] in " \t\n":
            i += 1
        if i < len(text) and text[i] == close:
            return i + 1, members
        if i >= len(text) or text[i] != ",":
            return None
        i += 1


def xml_children(text):
    """Returns the spans of an XML element's top-level child nodes (elements, comments, CDATA, and processing
    instructions) inside its root element, or None when the text isn't one element with its own end tag."""
    if not text.startswith("<") or not text.endswith(">"):
        return None
    head = re.match(r"<([^\s/>]+)(?:[^>\"']|\"[^\"]*\"|'[^']*')*>", text)
    if not head or head.group(0).endswith("/>") or not text.endswith(f"</{head.group(1)}>"):
        return None
    spans, depth, i, end = [], 0, head.end(), len(text) - len(f"</{head.group(1)}>")
    start = None
    while i < end:
        if text.startswith("<!--", i) or text.startswith("<![CDATA[", i) or text.startswith("<?", i):
            close = "-->" if text.startswith("<!--", i) else "]]>" if text.startswith("<![", i) else "?>"
            after = text.find(close, i)
            if after < 0:
                return None
            if depth == 0:
                spans.append((i, after + len(close)))
            i = after + len(close)
        elif text[i] == "<":
            tag = re.match(r"</?[^\s/>]+(?:[^>\"']|\"[^\"]*\"|'[^']*')*>", text[i:end])
            if not tag:
                return None
            if tag.group(0).startswith("</"):
                depth -= 1
                if depth < 0:
                    return None
                if depth == 0:
                    spans.append((start, i + tag.end()))
            elif tag.group(0).endswith("/>"):
                if depth == 0:
                    spans.append((i, i + tag.end()))
            else:
                if depth == 0:
                    start = i
                depth += 1
            i += tag.end()
        else:
            i += 1
    return spans if depth == 0 else None


def unordered(syntax, text, path):
    """Returns a value's text in a form where the members at a path (an object's members or an array's elements for
    JSON, the root's child nodes for XML, the elements for an array) are in one canonical order, each as its own raw
    text, and every other character of the text is kept as it is, or None when the text isn't well formed."""
    if syntax == "array":
        found = array_elements(text)
        return None if found is None else sorted(found)
    if syntax == "xml":
        try:
            ElementTree.fromstring(text)
        except ElementTree.ParseError:
            return None
        spans = xml_children(text)
    else:
        try:
            json.loads(text)
        except ValueError:
            return None
        start = len(text) - len(text.lstrip())
        found = json_end(text, start)
        for key in path:
            if not found or not found[1]:
                return None
            member = next(((s, e) for k, s, e in found[1] if k == json.dumps(key)), None)
            if member is None:
                return None
            start = member[0] + len(json.dumps(key))
            while text[start] in " \t\n:":
                start += 1
            found = json_end(text, start)
        if not found or found[1] is None:
            return None
        spans = [(s, e) for _, s, e in found[1]]
    if spans is None:
        return None
    frame, at = [], 0
    for s, e in spans:
        frame.append(text[at:s])
        at = e
    frame.append(text[at:])
    return frame, sorted(text[s:e] for s, e in spans)


def gathered(check, expected, received):
    """Returns whether two tables differ only in a column whose values an aggregate without ORDER BY builds: each
    received value is the expected value with the members `unordered` names in another order, or, given a list, holds
    as many different ones of the list as the expected value holds; every other value is equal."""
    _, syntax, column, path, pool = check
    mine, theirs = table(expected), table(received)
    if not mine or not theirs or len(mine[1]) != len(theirs[1]):
        return False
    rows, other = cells(mine[0], mine[1]), cells(theirs[0], theirs[1])
    names = cells(mine[0], [[mine[0][-2]]])[0][1]
    if column not in names or names != cells(theirs[0], [[theirs[0][-2]]])[0][1] or mine[2] != theirs[2]:
        return False
    k = names.index(column)
    for (_, a), (_, b) in zip(rows, other):
        if not a or not b or a[:k] + a[k + 1:] != b[:k] + b[k + 1:]:
            return False
        if pool is None:
            if unordered(syntax, a[k], path) is None or unordered(syntax, a[k], path) != unordered(syntax, b[k], path):
                return False
            continue
        mine_elements, theirs_elements, left = array_elements(a[k]), array_elements(b[k]), list(pool)
        if mine_elements is None or theirs_elements is None or len(mine_elements) != len(theirs_elements):
            return False
        for element in theirs_elements:
            if element not in left:
                return False
            left.remove(element)
    return True


class Cursors:
    """Follows the cursors a test's `cursor` checks name through its units: where each one stands, and which of its
    rows each position holds in Postgres' output and in the received one, as Postgres' DoPortalRunFetch moves it."""

    def __init__(self, test):
        self.checks = [(text, check) for name, text, check in EXCEPTIONS if name == test and check[0] == "cursor"]
        self.seen, self.open = {}, {}

    def declared(self, stmt, text):
        """Opens a listed cursor at its DECLARE, before its first row, with the rows of this DECLARE's turn."""
        for listed, check in self.checks:
            if stmt.portalname == check[1] and text.strip().rstrip(";") == listed.strip().rstrip(";"):
                turn = self.seen.get(listed, 0)
                self.seen[listed] = turn + 1
                if turn < len(check[2]):
                    rows, count = check[2][turn]
                    self.open[stmt.portalname] = {"rows": [tuple(row) for row in rows], "count": count, "at": 0,
                                                  "mine": {}, "theirs": {}}
                else:
                    self.open.pop(stmt.portalname, None)

    def positions(self, cursor, stmt):
        """Returns the positions a FETCH or MOVE reads, in the order it returns them, and moves the cursor."""
        at, count, many = cursor["at"], cursor["count"], stmt.howMany
        if stmt.direction == enums.FetchDirection.FETCH_ABSOLUTE:
            target = many if many >= 0 else count + 1 + many
        elif stmt.direction == enums.FetchDirection.FETCH_RELATIVE:
            target = at + many
        if stmt.direction in (enums.FetchDirection.FETCH_ABSOLUTE, enums.FetchDirection.FETCH_RELATIVE):
            cursor["at"] = min(max(target, 0), count + 1)
            return [target] if 1 <= target <= count else []
        step = 1 if stmt.direction == enums.FetchDirection.FETCH_FORWARD else -1
        if many == 0:
            return [at] if 1 <= at <= count else []
        read = []
        while len(read) < many and 1 <= at + step <= count:
            at += step
            read.append(at)
        cursor["at"] = at if len(read) == many else (count + 1 if step > 0 else 0)
        return read

    def fetched(self, script, expected, received):
        """Returns None unless a unit's last statement fetches from or moves a listed cursor; otherwise whether both
        outputs hold the rows its positions hold, each position keeping one row and each row of the cursor's rows taken
        at most once, with everything but the rows equal."""
        text = "\n".join("" if line.lstrip().startswith("\\") else line for line in script)
        try:
            parts = [(text[part], parse_sql(text[part])) for part in parser.split(text, with_parser=False,
                                                                                  only_slices=True)]
        except Exception:
            return None
        stmts = [(source, raw.stmt) for source, raws in parts for raw in raws]
        for source, stmt in stmts:
            if isinstance(stmt, ast.DeclareCursorStmt):
                self.declared(stmt, source)
        if not stmts or not isinstance(stmts[-1][1], ast.FetchStmt) or stmts[-1][1].portalname not in self.open:
            return None
        stmt = stmts[-1][1]
        cursor = self.open[stmt.portalname]
        read = self.positions(cursor, stmt)
        if stmt.ismove:
            return expected == received and expected[:1] == [f"MOVE {len(read)}"]
        mine, theirs = table(expected), table(received)
        if not mine or not theirs or mine[2] != theirs[2] or len(mine[1]) != len(read) or len(theirs[1]) != len(read):
            return False
        names = lambda head: cells(head, [[head[-2]]])[0][1]
        if names(mine[0]) != names(theirs[0]):
            return False
        for side, found in (("mine", cells(mine[0], mine[1])), ("theirs", cells(theirs[0], theirs[1]))):
            held = cursor[side]
            for position, (_, values) in zip(read, found):
                row = tuple(values)
                if position in held:
                    if held[position] != row:
                        return False
                elif row not in cursor["rows"] or list(held.values()).count(row) >= cursor["rows"].count(row):
                    return False
                held[position] = row
        return True


def excepted(test, script, expected, received, order=DEFINED):
    """Returns whether a unit of a test, whose statement returns rows in an order, is one of `EXCEPTIONS` and passes its
    check: `notices` by `noticed`, `outputs` by its list, and every other check only when the received table has the
    expected table's columns and number of rows."""
    query = "\n".join(script)
    check = next((valid for name, text, valid in EXCEPTIONS
                  if name == test and valid[0] != "cursor" and query.endswith(text)), None)
    if check and check[0] == "notices":
        return noticed(check[1], order, expected, received)
    if check and check[0] == "elements":
        return gathered(check, expected, received)
    if check and check[0] == "outputs":
        return received in check[1]
    if check and check[0] == "either":
        mine, theirs = table(expected), table(received)
        if not mine or not theirs or mine[0] != theirs[0] or mine[2] != theirs[2] or len(mine[1]) != len(theirs[1]):
            return False
        names = cells(mine[0], [[mine[0][-2]]])[0][1]
        k = names.index(check[1]) if check[1] in names else None
        return k is not None and all(
            a and b and a[:k] + a[k + 1:] == b[:k] + b[k + 1:] and b[k] in check[2]
            for (_, a), (_, b) in zip(cells(mine[0], mine[1]), cells(theirs[0], theirs[1])))
    mine, theirs = table(expected), table(received)
    if not check or not mine or not theirs:
        return False
    names = lambda head: cells(head, [[head[-2]]])[0][1]
    if (mine[0][:-2] != theirs[0][:-2] or names(mine[0]) != names(theirs[0]) or mine[2] != theirs[2]
            or len(mine[1]) != len(theirs[1])):
        return False
    rows, other = cells(mine[0], mine[1]), cells(theirs[0], theirs[1])
    if check[0] == "some_of":
        full = list(check[1])
        for _, values in other:
            if len(values) != 1 or values[0] not in full:
                return False
            full.remove(values[0])
        return True
    if check[0] == "joined":
        return (len(other) == 1 and len(other[0][1]) == 1 and other[0][1][0].startswith("\\x")
                and joined(other[0][1][0][2:], check[1], check[2]))
    return all(len(a) == len(b) and all(sorted(x.split("\n")) == sorted(y.split("\n")) for x, y in zip(a, b))
               for (_, a), (_, b) in zip(rows, other))


def units(script, output):
    """Splits a test's output into units, each the script's lines psql echoed before a stretch of output and that
    output. The script's blank lines are left out, since psql's own blank lines can't be told apart from them, and so
    is the data a COPY reads from the script, which psql doesn't echo."""
    sql, data = [], False
    for line in script:
        if data:
            data = line != "\\."
        elif line.strip():
            sql.append(line)
            data = bool(COPY_FROM.search(line))
    echoed = set()
    for block in difflib.SequenceMatcher(None, sql, output, autojunk=False).get_matching_blocks():
        echoed.update(range(block.b, block.b + block.size))
    found = []
    for i, line in enumerate(output):
        if i in echoed:
            if not found or found[-1][1]:
                found.append(([], []))
            found[-1][0].append(line)
        elif found:
            found[-1][1].append(line)
        else:
            found.append(([], [line]))
    return found


def explainers(script):
    """Returns the functions a script creates whose body runs a query it is given or an EXPLAIN, by name, each with its
    body's text."""
    return {m.group(1).lower(): m.group(3) for m in PLAN_FUNCTION.finditer("\n".join(script))
            if PLAN_TEXT.search(m.group(3)) or EXECUTE_ARGUMENT.search(m.group(3))}


def text_plan(stmt, functions):
    """Returns whether a statement is an EXPLAIN whose plan comes as text, or a SELECT of one of the functions
    `explainers` finds whose body or string arguments run an EXPLAIN and ask for no other format."""
    if isinstance(stmt, ast.ExplainStmt):
        return all(option.defname != "format" or option.arg.sval == "text" for option in stmt.options or ())
    if not (isinstance(stmt, ast.SelectStmt) and stmt.targetList and len(stmt.targetList) == 1
            and isinstance(stmt.targetList[0].val, ast.FuncCall)
            and stmt.targetList[0].val.funcname[-1].sval.lower() in functions):
        return False
    call = stmt.targetList[0].val
    texts = [functions[call.funcname[-1].sval.lower()]] + [
        arg.val.sval for arg in call.args or () if isinstance(arg, ast.A_Const) and isinstance(arg.val, ast.String)]
    return any(PLAN_TEXT.search(text) for text in texts) and not any(PLAN_FORMAT.search(text) for text in texts)


def choices(rows):
    """Returns what the planner chose in a text plan: each node, the line that starts the plan or an arrow, without the
    arrow and the parentheses EXPLAIN adds to it, and each node's planned workers, which the planner sizes from the
    tables; None when a node's line names no plan node, so that the rows are no plan."""
    found = []
    for i, line in enumerate(line for row in rows for line in row):
        stripped = line.strip()
        if i == 0 or stripped.startswith("->"):
            node = PLAN_COSTS.sub("", stripped.removeprefix("->").strip())
            if not PLAN_NODE.match(node):
                return None
            found.append(node)
        elif stripped.startswith("Workers Planned: "):
            found.append(stripped)
    return found


def planned(script, expected, received, functions):
    """Returns whether a unit's outputs differ only in the plan the planner chose, which the fork costs to its own
    storage: its last statement returns a text plan, as `text_plan` decides; both outputs end in one plan, their last
    table, under the same column name, with the same lines before it and nothing but blank lines after it, so that
    every other output of the unit compares whole; the plan's first node returned as many rows when EXPLAIN ran the
    statement; and both are plans whose choices differ, since a difference under the same choices is not one of
    plans."""
    text = "\n".join("" if line.lstrip().startswith("\\") else line for line in script)
    try:
        stmts = parse_sql(text[parser.split(text, with_parser=False, only_slices=True)[-1]])
    except Exception:
        return False
    last = lambda lines: max((i for i, line in enumerate(lines) if i and separates(line)), default=1) - 1
    before, after = last(expected), last(received)
    mine, theirs = table(expected[before:]), table(received[after:])
    return bool(stmts and text_plan(stmts[-1].stmt, functions) and mine and theirs and len(mine[0]) == 2
                and len(theirs[0]) == 2 and "|" not in mine[0][0] and expected[:before] == received[:after]
                and mine[0][0].strip() == theirs[0][0].strip()
                and not any(line.strip() for line in mine[2][1:] + theirs[2][1:])
                and mine[1] and theirs[1] and ACTUAL_ROWS.findall(mine[1][0][0]) == ACTUAL_ROWS.findall(theirs[1][0][0])
                and None not in (choices(mine[1]), choices(theirs[1])) and choices(mine[1]) != choices(theirs[1]))


def same(test, script, expected, received):
    """Returns whether a test's results differ from an expected output only in orders its statements leave undefined
    and in the plans its EXPLAINs show."""
    mine, theirs = units(script, expected), units(script, received)
    if [lines for lines, _ in mine] != [lines for lines, _ in theirs]:
        return False
    statements, cursors, functions = Statements(), Cursors(test), explainers(script)
    for (lines, out), (_, other) in zip(mine, theirs):
        order = statements.order(lines)
        fetched = cursors.fetched(lines, out, other)
        if fetched is not None:
            if not fetched:
                return False
            continue
        if out == other:
            continue
        if isinstance(order, tuple) and order[0] == "copy":
            if not copied(order, out, other):
                return False
        elif not (valid(order, out, other) or excepted(test, lines, out, other, order)
                  or planned(lines, out, other, functions)):
            return False
    return True


def read(path):
    """Returns a file's lines without their line ends."""
    with open(path, encoding="utf-8", errors="replace") as f:
        return [line.rstrip("\r\n") for line in f]


def reordered(build, name):
    """Returns the pg_regress tests of a meson test whose results differ from one of their expected files only as
    `same` allows, read from the diffs it left."""
    diffs = os.path.join(build, "testrun", *name.split("/"), "regression.diffs")
    if not os.path.exists(diffs):
        return set()
    found = set()
    for header in filter(None, map(DIFF_HEADER.match, read(diffs))):
        expected, results = header.group(1), header.group(2)
        test = os.path.basename(results)[:-len(".out")]
        stem = os.path.join(os.path.dirname(expected), test)
        script = os.path.join(os.path.dirname(os.path.dirname(expected)), "sql", test + ".sql")
        if not os.path.exists(script):
            continue
        sql, result = read(script), read(results)
        recorded = [] if name != "regress/regress" else glob.glob(os.path.join(ALTERNATIVES,
                                                                            glob.escape(test) + "_*.out"))
        if any(same(test, sql, read(path), result) for path in [stem + ".out", *glob.glob(stem + "_*.out"), *recorded]
               if os.path.exists(path)):
            found.add(test)
    return found


def meson(log):
    """Returns the tests and the completed meson tests of a `meson test` log."""
    tests, complete = {}, {}
    with open(log, encoding="utf-8") as f:
        for line in f:
            entry = json.loads(line)
            if entry["name"].startswith("setup - "):
                continue
            name = entry["name"].split(":", 1)[-1]
            stdout = (entry.get("stdout") or "").splitlines()
            statuses = [m for m in map(STATUS.match, stdout) if m]
            if statuses:
                passing = reordered(os.path.dirname(os.path.dirname(log)), name)
                for m in statuses:
                    tests[f"{name}:{m.group(2)}"] = "fail" if m.group(1) and m.group(2) not in passing else "ok"
                complete[name] = any(PLAN.match(line) for line in stdout)
            else:
                tests[name] = RESULTS.get(entry["result"], "fail")
                complete[name] = tests[name] != "fail"
    return tests, complete


def main():
    """Writes the results file for one log, or the file of a run whose suites weren't run."""
    args = [arg for arg in sys.argv[1:] if not arg.startswith("--")]
    if "--not-run" in sys.argv:
        tests, complete = {}, {}
    else:
        readers = {"--checks": checks, "--bats": bats, "--cargo": cargo}
        reader = next((readers[arg] for arg in sys.argv if arg in readers), meson)
        tests, complete = reader(args.pop(0))
    with open(args[0], "w", encoding="utf-8") as f:
        json.dump({"incomplete": "--incomplete" in sys.argv, "not_run": "--not-run" in sys.argv, "complete": complete,
                   "tests": tests}, f, indent=1, sort_keys=True)


if __name__ == "__main__":
    main()
