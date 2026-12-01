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

# VACUUM's truncation of a table's empty tail (bugs row 590), as heap's
# lazy_truncate_heap cuts the empty pages off a heap's end: a table whose tail
# blocks VACUUM freed whole shrinks to its last nonempty block, and its next
# insert takes the first tuple id past it, on the primary, on a standby, and
# after a crash at each step. Each expectation is heap's on the reference.

use strict;
use warnings FATAL => 'all';
use PostgreSQL::Test::Cluster;
use PostgreSQL::Test::Utils;
use Test::More;

if ($ENV{enable_injection_points} ne 'yes')
{
	plan skip_all => 'Injection points not supported by this build';
}

my $node = PostgreSQL::Test::Cluster->new('truncate');
$node->init(allows_streaming => 1);
$node->append_conf('postgresql.conf', 'autovacuum = off');
$node->start;
if (!$node->check_extension('injection_points'))
{
	plan skip_all => 'Extension injection_points not installed';
}
$node->safe_psql('postgres', 'CREATE EXTENSION injection_points');
$node->backup('truncate_backup');
my $standby = PostgreSQL::Test::Cluster->new('truncate_standby');
$standby->init_from_backup($node, 'truncate_backup', has_streaming => 1);
$standby->start;

# size returns a table's main fork's size in blocks on a node.
sub size
{
	my ($on, $table) = @_;
	return $on->safe_psql('postgres',
		"SELECT pg_relation_size('$table') / current_setting('block_size')::int"
	);
}

# inserted inserts a row into a table and returns the ctid it took.
sub inserted
{
	my ($table, $value) = @_;
	return $node->safe_psql('postgres',
		"INSERT INTO $table VALUES ($value) RETURNING ctid");
}

# The regress shape (vacuum and reloptions): an aborted insert's tuple id is
# the table's only one, and VACUUM frees it and cuts the table to nothing.
$node->safe_psql('postgres',
	'CREATE TABLE aborted (i int NOT NULL, j text) WITH (autovacuum_enabled = false)'
);
$node->psql('postgres', 'INSERT INTO aborted VALUES (1, NULL), (NULL, NULL)');
is(size($node, 'aborted'), '1', 'an aborted insert leaves one block');
$node->safe_psql('postgres', 'VACUUM aborted');
is(size($node, 'aborted'),
	'0', 'VACUUM cuts a table whose only tuple id it freed to nothing');
is( $node->safe_psql(
		'postgres', "INSERT INTO aborted VALUES (2, 'x') RETURNING ctid"),
	'(0,1)',
	'the next insert takes the first tuple id');

# A table emptied by DELETE over several blocks shrinks to nothing, and with
# vacuum_truncate off it keeps every block.
$node->safe_psql('postgres',
	"CREATE TABLE emptied (k int, pad text); INSERT INTO emptied SELECT g, repeat('x', 500) FROM generate_series(1, 200) g"
);
my $blocks = size($node, 'emptied');
cmp_ok($blocks, '>', 1, 'the table fills several blocks');
$node->safe_psql('postgres',
	"CREATE TABLE kept (k int, pad text) WITH (vacuum_truncate = false); INSERT INTO kept SELECT g, repeat('x', 500) FROM generate_series(1, 200) g"
);
$node->safe_psql('postgres',
	'DELETE FROM emptied; DELETE FROM kept; VACUUM emptied; VACUUM kept');
is(size($node, 'emptied'), '0', 'VACUUM cuts a table DELETE emptied');
is(size($node, 'kept'),
	$blocks, 'with vacuum_truncate off VACUUM keeps every block');

# A tail whose last block keeps a row isn't cut, and only the blocks past the
# last nonempty one go.
$node->safe_psql('postgres',
	"CREATE TABLE tail (k int, pad text); INSERT INTO tail SELECT g, repeat('x', 500) FROM generate_series(1, 200) g"
);
my $middle = $node->safe_psql('postgres',
	"SELECT min(k) FROM tail WHERE (ctid::text::point)[0] = 1");
$node->safe_psql('postgres',
	"DELETE FROM tail WHERE (ctid::text::point)[0] > 1; VACUUM tail");
is(size($node, 'tail'),
	'2', 'VACUUM cuts only the blocks past the last nonempty one');
$node->safe_psql('postgres',
	"DELETE FROM tail WHERE k <> $middle; VACUUM tail");
is(size($node, 'tail'), '2', 'a kept row in the last block keeps its block');

# A reader holding a snapshot that still sees the deleted rows keeps their
# tuple ids taken, so nothing is cut, as heap's pages keep their dead tuples.
$node->safe_psql('postgres',
	"CREATE TABLE seen (k int, pad text); INSERT INTO seen SELECT g, repeat('x', 500) FROM generate_series(1, 200) g"
);
my $seen_blocks = size($node, 'seen');
my $reader = $node->background_psql('postgres');
$reader->query_safe(
	'BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT count(*) FROM seen');
$node->safe_psql('postgres', 'DELETE FROM seen; VACUUM seen');
is(size($node, 'seen'),
	$seen_blocks, 'an older snapshot keeps the deleted rows and every block');
$reader->query_safe('COMMIT');
$reader->quit;
$node->safe_psql('postgres', 'VACUUM seen');
is(size($node, 'seen'), '0', 'once the snapshot ends VACUUM cuts the table');

# A standby replaying the truncation reaches the primary's size and the same
# next tuple id.
$node->wait_for_replay_catchup($standby);
is(size($standby, 'emptied'),
	'0', "a standby's table is cut as the primary's");
is(size($standby, 'aborted'),
	'1', "a standby's table holds the primary's insert after the cut");

# A crash right after the truncating VACUUM restarts with the cut table, and
# the next insert takes the first tuple id.
$node->safe_psql('postgres',
	"CREATE TABLE crashed (k int, pad text); INSERT INTO crashed SELECT g, repeat('x', 500) FROM generate_series(1, 200) g; DELETE FROM crashed; VACUUM crashed"
);
$node->stop('immediate');
$node->start;
is(size($node, 'crashed'), '0', 'a crash after the cut keeps the table cut');
is(inserted('crashed', 1),
	'(0,1)', 'after the crash the next insert takes the first tuple id');

# A VACUUM that fails after truncating the free space map and before its cut
# is logged leaves the table's size, and the next VACUUM cuts it.
$node->safe_psql('postgres',
	"CREATE TABLE halfway (k int, pad text); INSERT INTO halfway SELECT g, repeat('x', 500) FROM generate_series(1, 200) g; DELETE FROM halfway"
);
my $halfway_blocks = size($node, 'halfway');
$node->safe_psql('postgres',
	"SELECT injection_points_attach('doltgres-vacuum-truncating', 'error')");
my ($ret, $stdout, $stderr) = $node->psql('postgres', 'VACUUM halfway');
like(
	$stderr,
	qr/error triggered for injection point doltgres-vacuum-truncating/,
	'the VACUUM fails between its two records');
$node->safe_psql('postgres',
	"SELECT injection_points_detach('doltgres-vacuum-truncating')");
$node->stop('immediate');
$node->start;
is(size($node, 'halfway'),
	$halfway_blocks,
	'a crash after only the free space map was cut keeps the size');
$node->safe_psql('postgres', 'VACUUM halfway');
is(size($node, 'halfway'), '0', 'the next VACUUM cuts the table');

# Inserts after the cut's lock is released and before anything folds the cut
# take the lowered counter's tuple ids, and a crash in that window replays the
# cut and then the inserts, each advancing the counter past its tuple id.
$node->safe_psql('postgres',
	"CREATE TABLE racing (k int, pad text); INSERT INTO racing SELECT g, repeat('x', 500) FROM generate_series(1, 200) g; DELETE FROM racing"
);
$node->safe_psql('postgres',
	"SELECT injection_points_attach('doltgres-vacuum-truncated', 'wait')");
my $vacuum = $node->background_psql('postgres');
$vacuum->query_until(qr/started/, "\\echo started\nVACUUM racing;\n");
$node->wait_for_event('client backend', 'doltgres-vacuum-truncated');
is(inserted('racing', 1),
	'(0,1)', 'an insert after the cut takes the first tuple id');
is(inserted('racing', 2), '(0,2)', 'the next takes the one after it');
$node->stop('immediate');
eval { $vacuum->quit };
$node->start;
is( $node->safe_psql('postgres', 'SELECT ctid, k FROM racing ORDER BY k'),
	"(0,1)|1\n(0,2)|2",
	'the replayed cut and inserts keep their tuple ids after the crash');
is(inserted('racing', 3),
	'(0,3)', 'the counter replay advanced takes the next tuple id');

# A snapshot taken after the delete holds the horizon through the truncating
# VACUUM, the inserts after it, and a checkpoint, so no fold passes the cut;
# a crash then replays from the checkpoint's saved counter, which holds the
# cut and the inserts, and no tuple id is handed out twice (bugs row 590).
$node->safe_psql('postgres',
	"CREATE TABLE refilled (k int, pad text); INSERT INTO refilled SELECT g, repeat('x', 500) FROM generate_series(1, 200) g; DELETE FROM refilled"
);
my $holder = $node->background_psql('postgres');
$holder->query_safe(
	'BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT count(*) FROM pg_class');
$node->safe_psql('postgres', 'VACUUM refilled');
is(size($node, 'refilled'),
	'0', 'a snapshot taken after the delete keeps nothing from the cut');
is(inserted('refilled', 1),
	'(0,1)', 'an insert after the cut takes the first tuple id');
is(inserted('refilled', 2), '(0,2)', 'the next takes the one after it');
$node->safe_psql('postgres', 'CHECKPOINT');
is(inserted('refilled', 3), '(0,3)', 'an insert after a checkpoint too');
$node->stop('immediate');
eval { $holder->quit };
$node->start;
is( $node->safe_psql('postgres', 'SELECT ctid, k FROM refilled ORDER BY k'),
	"(0,1)|1\n(0,2)|2\n(0,3)|3",
	'the replayed inserts keep their tuple ids after the crash');
is(inserted('refilled', 4),
	'(0,4)', 'the next insert takes the tuple id after them');

# The same with a clean shutdown: the start loads the checkpoint's cut, which
# holds the truncation its base predates, and takes the counter down to it.
$node->safe_psql('postgres',
	"CREATE TABLE cleanly (k int, pad text); INSERT INTO cleanly SELECT g, repeat('x', 500) FROM generate_series(1, 200) g; DELETE FROM cleanly"
);
$holder = $node->background_psql('postgres');
$holder->query_safe(
	'BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT count(*) FROM pg_class');
$node->safe_psql('postgres', 'VACUUM cleanly');
is(inserted('cleanly', 1),
	'(0,1)', 'an insert after the cut takes the first tuple id');
$holder->quit;
$node->stop;
$node->start;
is(size($node, 'cleanly'),
	'1', 'a clean start keeps the cut table at its one block');
is( inserted('cleanly', 2),
	'(0,2)',
	'after a clean start the next insert takes the tuple id after the first');

# A standby that replayed a cut its base predates, promoted, keeps the cut and
# hands out the tuple ids after the primary's.
$node->safe_psql('postgres',
	"CREATE TABLE promoted (k int, pad text); INSERT INTO promoted SELECT g, repeat('x', 500) FROM generate_series(1, 200) g; DELETE FROM promoted"
);
$holder = $node->background_psql('postgres');
$holder->query_safe(
	'BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT count(*) FROM pg_class');
$node->safe_psql('postgres', 'VACUUM promoted');
is(inserted('promoted', 1),
	'(0,1)', 'an insert after the cut takes the first tuple id');
$node->safe_psql('postgres', 'CHECKPOINT');
$node->wait_for_replay_catchup($standby);
$holder->quit;
$node->stop;
$standby->promote;
is(size($standby, 'promoted'),
	'1', 'the promoted standby keeps the cut table at its one block');
is( $standby->safe_psql(
		'postgres', "INSERT INTO promoted VALUES (2) RETURNING ctid"),
	'(0,2)',
	'the promoted standby hands out the tuple id after the primary\'s');

$standby->stop;

# A checkpoint whose redo point precedes the truncation and whose save reads
# the counter after it saves the cut with the truncation's LSN, so the
# crash's redo, replaying the truncation from that redo point, skips the cut
# the saved counter already holds.
$node->start;
$node->safe_psql('postgres',
	"CREATE TABLE pointed (k int, pad text); INSERT INTO pointed SELECT g, repeat('x', 500) FROM generate_series(1, 200) g; DELETE FROM pointed"
);
$node->safe_psql('postgres',
	"SELECT injection_points_attach('doltgres-runs-checkpointing', 'wait')");
my $checkpoint = $node->background_psql('postgres');
$checkpoint->query_until(qr/started/, "\\echo started\nCHECKPOINT;\n");
$node->wait_for_event('checkpointer', 'doltgres-runs-checkpointing');
$node->safe_psql('postgres',
	"SELECT injection_points_detach('doltgres-runs-checkpointing')");
$node->safe_psql('postgres', 'VACUUM pointed');
is(inserted('pointed', 1),
	'(0,1)', 'an insert after the cut takes the first tuple id');
$node->safe_psql('postgres',
	"SELECT injection_points_wakeup('doltgres-runs-checkpointing')");
$checkpoint->quit;
$node->stop('immediate');
$node->start;
is(size($node, 'pointed'),
	'1', 'the crash replays to the cut table at its one block');
is(inserted('pointed', 2),
	'(0,2)', 'the next insert takes the tuple id after the first');

$node->stop;

done_testing();
