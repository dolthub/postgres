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

# ALTER TABLE SET STORAGE changes only later writes (bugs row 591), as heap's
# does: a row stored before it reads as it was written, inline or out of line,
# rows written after it follow the new storage, and VACUUM FULL's rewrite
# places every row by the new storage, on the primary and on a standby. Each
# expectation is heap's on the reference.

use strict;
use warnings FATAL => 'all';
use PostgreSQL::Test::Cluster;
use PostgreSQL::Test::Utils;
use Test::More;

my $node = PostgreSQL::Test::Cluster->new('storage');
$node->init(allows_streaming => 1);
$node->start;
$node->backup('storage_backup');
my $standby = PostgreSQL::Test::Cluster->new('storage_standby');
$standby->init_from_backup($node, 'storage_backup', has_streaming => 1);
$standby->start;

# placed returns each row's id, whether its value is inline, and its value's
# fifth to fourteenth characters, on a node.
sub placed
{
	my ($on) = @_;
	return $on->safe_psql('postgres',
		"SELECT id, pg_column_toast_chunk_id(f1) IS NULL, substr(f1, 5, 10) FROM stored ORDER BY id"
	);
}

$node->safe_psql('postgres',
	"CREATE TABLE stored (id int, f1 text STORAGE plain); INSERT INTO stored VALUES (1, repeat('a', 7000)), (2, 'short value')"
);
$node->safe_psql('postgres',
	'ALTER TABLE stored ALTER COLUMN f1 SET STORAGE EXTERNAL');
is( placed($node),
	"1|t|aaaaaaaaaa\n2|t|t value",
	'rows stored under PLAIN stay as written after SET STORAGE EXTERNAL');
$node->safe_psql('postgres',
	"INSERT INTO stored VALUES (3, repeat('b', 7000))");
is( placed($node),
	"1|t|aaaaaaaaaa\n2|t|t value\n3|f|bbbbbbbbbb",
	'a row written after SET STORAGE EXTERNAL goes out of line');
$node->safe_psql('postgres',
	'ALTER TABLE stored ALTER COLUMN f1 SET STORAGE PLAIN');
is( placed($node),
	"1|t|aaaaaaaaaa\n2|t|t value\n3|f|bbbbbbbbbb",
	'SET STORAGE PLAIN leaves a row stored out of line as written');
$node->wait_for_replay_catchup($standby);
is(placed($standby), placed($node),
	"a standby reads every row as the primary's");
$node->safe_psql('postgres',
	'ALTER TABLE stored ALTER COLUMN f1 SET STORAGE EXTERNAL; VACUUM FULL stored'
);
is( placed($node),
	"1|f|aaaaaaaaaa\n2|t|t value\n3|f|bbbbbbbbbb",
	"VACUUM FULL's rewrite places every row by the new storage");
$node->wait_for_replay_catchup($standby);
is(placed($standby), placed($node),
	"a standby reads the rewritten rows as the primary's");

# An index's INCLUDE column takes the column's new storage too, and its
# entries written under PLAIN read as written: an index-only scan returns
# every value whole, before and after an UPDATE of another column and a
# DELETE, the index then lists the rows an index built from the table lists,
# and a standby's index reads as the primary's.
$node->safe_psql(
	'postgres', q{
CREATE EXTENSION doltgres_test;
CREATE TABLE included (id int, n int, f1 text STORAGE plain);
CREATE INDEX included_i ON included (id) INCLUDE (f1);
INSERT INTO included SELECT g, 0, repeat(chr(96 + g), 2000) FROM generate_series(1, 4) g;
ALTER TABLE included ALTER COLUMN f1 SET STORAGE EXTERNAL;
});

# scanned returns the index-only scan's plan and each row's id and whether
# its value is the one written, on a node.
sub scanned
{
	my ($on) = @_;
	return $on->safe_psql('postgres',
			"SET enable_seqscan = off; SET enable_bitmapscan = off;\n"
		  . "EXPLAIN (COSTS OFF) SELECT id, f1 FROM included WHERE id > 0;\n"
		  . "SELECT id, f1 = repeat(chr(96 + id), 2000) FROM included WHERE id > 0 ORDER BY id"
	);
}
my $scan_plan =
  "Index Only Scan using included_i on included\n  Index Cond: (id > 0)";
is( scanned($node),
	"$scan_plan\n1|t\n2|t\n3|t\n4|t",
	'an index-only scan reads the entries written under PLAIN whole');
$node->safe_psql('postgres',
	'UPDATE included SET n = 1 WHERE id = 2; DELETE FROM included WHERE id = 3; VACUUM included'
);
is(scanned($node), "$scan_plan\n1|t\n2|t\n4|t",
	'after an UPDATE of another column and a DELETE it reads the rows left');
$node->safe_psql('postgres',
	'CREATE INDEX included_j ON included (id) INCLUDE (f1); VACUUM included');
is( $node->safe_psql(
		'postgres', "SELECT doltgres_test_index_base('included_i')"),
	$node->safe_psql(
		'postgres', "SELECT doltgres_test_index_base('included_j')"),
	'the index lists the rows an index built from the table lists');
$node->wait_for_replay_catchup($standby);
is(scanned($standby), scanned($node),
	"a standby's index-only scan reads the primary's entries whole");

$standby->stop;
$node->stop;

done_testing();
