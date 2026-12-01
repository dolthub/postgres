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

# A committed transaction's out-of-line values leave the working state's
# chunk delta once no storage of the repository is unfolded past its commit
# (bugs row 301): committed inserts and updates of large EXTERNAL values,
# then a fold of the table and its TOAST storage, leave the delta at its size
# before the inserts, and a cursor opened before the fold reads every value
# after it; and at delta_memory 1MB, rows inserted, half deleted,
# and folded in one transaction, an update of half of them, a save, and a fold
# leave the delta room for the update of the other half, which finishes (bugs
# row 407); and the delta's readings count only pages a free pass couldn't
# free, once a pass left none, so a reader holding the delta doesn't skew
# them (bugs row 567).

use strict;
use warnings FATAL => 'all';
use PostgreSQL::Test::Cluster;
use PostgreSQL::Test::Utils;
use Test::More;

# used returns the bytes the delta holds after a free pass that left no
# retirement unfreed, once one does, so a reader's epoch covering a retirement
# doesn't count it (bugs row 567); it fails naming the bytes used when a
# retirement stays unfreed past the default timeout.
sub used
{
	my ($node) = @_;

	foreach (1 .. 10 * $PostgreSQL::Test::Utils::timeout_default)
	{
		my $used =
		  $node->safe_psql('postgres',
			'SELECT doltgres_test_delta(23, 0, 0)');
		return $used if $used >= 0;
		select(undef, undef, undef, 0.1);
	}
	die 'a retirement stayed unfreed past the timeout, with '
	  . $node->safe_psql('postgres', 'SELECT doltgres_test_delta(0, 0, 0)')
	  . ' bytes used';
}

# folded folds a table and its TOAST storage, whose value map names the table's out-of-line values.
sub folded
{
	my ($node, $table) = @_;

	$node->safe_psql('postgres',
		"SELECT doltgres_test_fold('$table'); SELECT doltgres_test_fold(reltoastrelid) FROM pg_class WHERE oid = '$table'::regclass"
	);
}

my $node = PostgreSQL::Test::Cluster->new('ended');
$node->init;
$node->append_conf('postgresql.conf',
	"delta_memory = 32MB\nfold_threshold = 1GB\nfold_timeout = 3600s\nautovacuum = off");
$node->start;
$node->safe_psql(
	'postgres', q{
CREATE EXTENSION doltgres_test;
CREATE TABLE large (k int4, v text);
ALTER TABLE large ALTER COLUMN v SET STORAGE EXTERNAL;
SELECT doltgres_test_fold('large');
});
my $before = used($node);
$node->safe_psql('postgres', 'INSERT INTO large SELECT g, repeat(md5(g::text), 600) FROM generate_series(1, 40) g');
$node->safe_psql('postgres', "UPDATE large SET v = v || 'y'");
my $written = used($node);
folded($node, 'large');
my $folded = used($node);
note("the delta held $before bytes before the inserts, $written after the update, and $folded after the fold");
cmp_ok($written, '>', $before + 1024 * 1024, 'the inserts and the update take more than a megabyte of the delta');
cmp_ok($folded, '<=', $before, 'the fold leaves the delta at its size before the inserts');
is($node->safe_psql('postgres', "SELECT count(*), sum(length(v)) FROM large"),
	'40|768040', 'every value reads back after the fold');

# A cursor opened before the fold reads, after the fold took its values' chunks out of the delta, the copies the fold placed in its packs.
$node->safe_psql(
	'postgres', q{
CREATE TABLE cursored (k int4, v text);
ALTER TABLE cursored ALTER COLUMN v SET STORAGE EXTERNAL;
});
folded($node, 'cursored');
$before = used($node);
$node->safe_psql('postgres',
	"INSERT INTO cursored SELECT g, repeat(md5('cursored' || g), 600) FROM generate_series(1, 20) g");
my $expected = $node->safe_psql('postgres', 'SELECT string_agg(md5(v), \',\' ORDER BY k) FROM cursored');
my $cursor = $node->background_psql('postgres');
$cursor->query_safe('BEGIN ISOLATION LEVEL REPEATABLE READ');
$cursor->query_safe('DECLARE c NO SCROLL CURSOR FOR SELECT k, md5(v) FROM cursored');
my $first = $cursor->query_safe('FETCH 1 FROM c');
folded($node, 'cursored');
my $rest = $cursor->query_safe('FETCH ALL FROM c');
$cursor->query_safe('COMMIT');
$cursor->quit;
my %read = map { split /\|/ } split(/\n/, "$first\n$rest");
is(join(',', map { $read{$_} } sort { $a <=> $b } keys %read),
	$expected, 'the cursor reads every value after the fold');
cmp_ok(used($node), '<=', $before,
	'a free pass after the cursor ends, with no fold since, leaves the delta at its size before the inserts');
$node->stop;

my $small = PostgreSQL::Test::Cluster->new('small');
$small->init;
$small->append_conf('postgresql.conf',
	"delta_memory = 1MB\nfold_threshold = 1GB\nfold_timeout = 3600s\nautovacuum = off");
$small->start;
$small->safe_psql(
	'postgres', q{
CREATE EXTENSION doltgres_test;
CREATE TABLE restarted (k int4, v text);
ALTER TABLE restarted ALTER COLUMN v SET STORAGE EXTERNAL;
SELECT doltgres_test_fold('restarted');
});
$before = used($small);
$small->safe_psql(
	'postgres', q{
BEGIN;
INSERT INTO restarted SELECT g, repeat(md5(g::text), 100) FROM generate_series(1, 400) g;
DELETE FROM restarted WHERE k % 2 = 0;
SELECT doltgres_test_fold('restarted');
COMMIT;
});
$small->safe_psql('postgres', "UPDATE restarted SET v = v || 'y' WHERE k <= 200");
$small->safe_psql('postgres', 'SELECT doltgres_test_save()');
folded($small, 'restarted');
$folded = used($small);
note("the small delta held $before bytes before the inserts and $folded after the fold");
cmp_ok($folded, '<=', $before, 'the fold leaves the small delta at its size before the inserts');
my ($code, $stdout, $stderr) = $small->psql('postgres',
	"SET statement_timeout = '60s'; UPDATE restarted SET v = v || 'y' WHERE k > 200");
is($code, 0, 'the update of the other half finishes') or diag($stderr);
is($small->safe_psql('postgres', "SELECT count(*), sum(length(v)) FROM restarted"),
	'200|640200', 'every value reads back after the updates');
$small->stop;

# A reader holding the delta from before a retirement keeps a free pass from
# freeing the retired pages: a reading after that pass counts them, above the
# reading before the inserts the fold retired, as the small delta's check above
# once failed (bugs row 566), and the settled reading answers none until the
# reader ends, then the delta's size without them, not above it (bugs row 567).
SKIP:
{
	skip 'Injection points not supported by this build', 4
	  if $ENV{enable_injection_points} ne 'yes';
	my $held = PostgreSQL::Test::Cluster->new('held');
	$held->init;
	$held->append_conf('postgresql.conf',
		"fold_threshold = 1GB\nfold_timeout = 3600s");
	$held->start;
	$held->safe_psql(
		'postgres', q{
CREATE EXTENSION doltgres_test;
CREATE EXTENSION injection_points;
CREATE TABLE reading (k int4 PRIMARY KEY, v int4, w text);
CREATE INDEX ON reading (v);
INSERT INTO reading SELECT g, g, 'old' FROM generate_series(1, 100) g;
SELECT doltgres_test_fold('reading');
UPDATE reading SET w = 'new' WHERE k = 3;
CREATE TABLE retiring (k int4 PRIMARY KEY, v text);
});
	my $before = used($held);
	$held->safe_psql('postgres',
		"INSERT INTO retiring SELECT g, repeat('r', 200) FROM generate_series(1, 1000) g"
	);
	my $reader = $held->background_psql('postgres');
	$reader->query_safe(
		"SELECT injection_points_set_local(); SELECT injection_points_attach('doltgres-fetch-key-read', 'wait')"
	);
	$reader->query_until(qr/held/,
		"\\echo held\nSET enable_seqscan = off; SET enable_bitmapscan = off; SET enable_indexonlyscan = off; SELECT count(*) FROM reading WHERE v <= 3;\n"
	);
	$held->wait_for_event('client backend', 'doltgres-fetch-key-read');
	$held->safe_psql('postgres', "SELECT doltgres_test_fold('retiring')");
	my ($settled, $passed) = split /\n/,
	  $held->safe_psql('postgres',
		'SELECT doltgres_test_delta(23, 0, 0); SELECT doltgres_test_delta(0, 0, 0)'
	  );
	is($settled, '-1',
		'the settled reading answers none while a reader holds the delta from before a retirement'
	);
	$held->safe_psql('postgres',
		"SELECT injection_points_detach('doltgres-fetch-key-read'); SELECT injection_points_wakeup('doltgres-fetch-key-read')"
	);
	$reader->query_safe('SELECT 1');
	$reader->quit;
	my $after = used($held);
	note(
		"a pass under the reader read $passed bytes used, the settled reading $after after it"
	);
	cmp_ok($after, '<', $passed,
		'a reading after a pass under the reader counted the retired pages the settled reading frees'
	);
	cmp_ok($passed, '>', $before,
		'a reading after a pass under the reader is above the reading before the inserts'
	);
	cmp_ok($after, '<=', $before,
		'the settled reading after the reader ends is not above the reading before the inserts'
	);
	$held->stop;
}

done_testing();
