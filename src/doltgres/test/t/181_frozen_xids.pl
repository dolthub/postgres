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

# A fork table's relfrozenxid and relminmxid follow VACUUM, and the commit log
# keeps the status of every xid an unfolded version names (H4; bugs row 104).
# VACUUM folds the table and its fork indexes before its free (design item 5),
# then sets relfrozenxid to the oldest xid their unfolded versions name, capped
# at its OldestXmin, so datfrozenxid advances past a fork table. A fork table
# created and dropped leaves identity tree versions of its writers, which no
# relfrozenxid covers, until the next checkpoint's save folds them: the commit
# log's truncation, on a primary and on a standby alike, stops at the oldest
# writer the commit status table holds an entry of.

use strict;
use warnings FATAL => 'all';
use PostgreSQL::Test::Cluster;
use PostgreSQL::Test::Utils;
use Test::More;

my $settings =
  "autovacuum = off\ncheckpoint_timeout = 1h\nmax_wal_size = 10GB\nfold_threshold = 1GB\nfold_timeout = 3600s\nmax_prepared_transactions = 2";
my $node = PostgreSQL::Test::Cluster->new('frozen');
$node->init;
$node->append_conf('postgresql.conf', $settings);
$node->start;
$node->safe_psql('postgres',
	'CREATE EXTENSION xid_wraparound; CREATE EXTENSION injection_points; CREATE EXTENSION doltgres_test; ALTER DATABASE template0 ALLOW_CONNECTIONS true'
);

# consumed consumes xids on a node in steps, as xid_wraparound's tests do, so
# no one call runs long.
sub consumed
{
	my ($server, $count) = @_;
	$server->safe_psql('postgres', 'SELECT consume_xids(500000)')
	  for 1 .. $count / 500000;
}

# frozen freezes every database of a node.
sub frozen
{
	my ($server) = @_;
	$server->command_ok(
		[
			'vacuumdb', '--all', '--freeze',
			'--port' => $server->port,
			'--host' => $server->host
		],
		'every database is frozen');
}

# below says whether a table's relfrozenxid is at or below an xid.
sub below
{
	my ($table, $xid) = @_;
	return $node->safe_psql('postgres',
		"SELECT relfrozenxid::text::bigint <= $xid FROM pg_class WHERE relname = '$table'"
	);
}

# VACUUM folds a fork table and its index: a test fold after it has nothing
# to install, and the index's base holds its entries.
$node->safe_psql('postgres',
	"CREATE TABLE folded (k int4, v text); CREATE INDEX folded_k ON folded (k); INSERT INTO folded SELECT g, repeat('v', 3000) FROM generate_series(1, 20) g; VACUUM folded"
);
is( $node->safe_psql(
		'postgres',
		"SELECT doltgres_test_fold('folded'), doltgres_test_index_base('folded_k') <> ''"
	),
	'f|t',
	'VACUUM folds an unfolded fork table and its index');

# A prepared transaction's version, which VACUUM can't fold, holds the
# table's relfrozenxid at or below its writer; once the transaction commits,
# the next VACUUM's fold applies it and relfrozenxid moves past it.
my $prepared = $node->safe_psql('postgres',
	"CREATE TABLE held (k int4); BEGIN; INSERT INTO held VALUES (1); SELECT pg_current_xact_id(); PREPARE TRANSACTION 'held'"
);
$node->safe_psql('postgres', 'VACUUM held');
is(below('held', $prepared),
	't', "a prepared writer's unfolded version holds relfrozenxid");
$node->safe_psql('postgres', "COMMIT PREPARED 'held'; VACUUM held");
is(below('held', $prepared),
	'f', 'relfrozenxid moves on once a fold applied the version');

# An index storage holding the only unfolded version of an old writer holds
# relfrozenxid: VACUUM waits at its table's fold, its index's fold then fails,
# a WARNING naming both, and the table's alone applies the writer's row.
my $indexed = $node->safe_psql('postgres',
	'CREATE TABLE indexed (k int4); CREATE INDEX indexed_k ON indexed (k); INSERT INTO indexed VALUES (1) RETURNING pg_current_xact_id()'
);
$node->safe_psql('postgres',
	"SELECT injection_points_attach('doltgres-fold-relation', 'wait')");
my $vacuuming = $node->background_psql('postgres', on_error_stop => 0);
$vacuuming->query_until(qr/started/,
	"\\echo started\nVACUUM indexed;\n\\echo vacuumed\n");
$node->wait_for_event('client backend', 'doltgres-fold-relation');
$node->safe_psql('postgres',
	"SELECT injection_points_detach('doltgres-fold-relation'); SELECT injection_points_attach('doltgres-fold-relation', 'error'); SELECT injection_points_wakeup('doltgres-fold-relation')"
);
$vacuuming->query_until(qr/vacuumed/, '');
like(
	$vacuuming->{stderr},
	qr/WARNING:  could not fold index "indexed_k" of table "indexed"/,
	"a failing fold is a WARNING naming the table and the index");
$vacuuming->quit;
$node->safe_psql('postgres',
	"SELECT injection_points_detach('doltgres-fold-relation')");
is(below('indexed', $indexed),
	't',
	"an unfolded fork index entry's writer holds its table's relfrozenxid");
$node->safe_psql('postgres', 'VACUUM indexed');
is(below('indexed', $indexed),
	'f', "relfrozenxid moves on once the index's fold applies the entry");

# datfrozenxid and datminmxid advance past fork tables: xids and a multixact
# are consumed, the latter by two shared locks of one catalog row, and every
# database is frozen.
my ($datfrozen, $datminmxid) = split /\|/,
  $node->safe_psql('postgres',
	"SELECT datfrozenxid::text::bigint, datminmxid::text::bigint FROM pg_database WHERE datname = 'postgres'"
  );
my $created = $node->safe_psql('postgres',
	"CREATE TABLE toasted (v text); INSERT INTO toasted VALUES (repeat(md5('v'), 2000)) RETURNING pg_current_xact_id()"
);
my $sharer = $node->background_psql('postgres');
$sharer->query_safe(
	"BEGIN; SELECT FROM pg_database WHERE datname = 'postgres' FOR SHARE");
$node->safe_psql('postgres',
	"BEGIN; SELECT FROM pg_database WHERE datname = 'postgres' FOR SHARE; COMMIT"
);
$sharer->query_safe('COMMIT');
$sharer->quit;
consumed($node, 1000000);
frozen($node);
is( below('toasted', $created),
	'f',
	"VACUUM advances a fork table's relfrozenxid past its writers once it folds them"
);
is( $node->safe_psql(
		'postgres',
		"SELECT datfrozenxid::text::bigint > $datfrozen AND datminmxid::text::bigint > $datminmxid FROM pg_database WHERE datname = 'postgres'"
	),
	't',
	'datfrozenxid and datminmxid advance past the fork tables');

# The H4 form, on a node whose databases hold no fork table once the dropped
# one is gone, with a standby that has had no restartpoint since, not a hot
# one, since the xids consumed would pass its known assigned xids' room: the primary
# keeps the segment of the identity tree's writers until its checkpoint's save
# folds their versions, then truncates it; the standby keeps it until its own
# save, so a promotion's CREATE of the same name reads their status.
my $primary = PostgreSQL::Test::Cluster->new('frozen_primary');
$primary->init(allows_streaming => 1);
$primary->append_conf('postgresql.conf', $settings);
$primary->start;
$primary->safe_psql('postgres',
	'CREATE EXTENSION xid_wraparound; ALTER DATABASE template0 ALLOW_CONNECTIONS true'
);
$primary->backup('frozen_backup');
my $standby = PostgreSQL::Test::Cluster->new('frozen_standby');
$standby->init_from_backup($primary, 'frozen_backup', has_streaming => 1);
$standby->append_conf('postgresql.conf', "$settings\nhot_standby = off");
$standby->start;

# segment returns the pg_xact segment file an xid's status is in.
sub segment
{
	my ($server, $xid) = @_;
	return $server->data_dir
	  . sprintf('/pg_xact/%04X', int(($xid % 2**32) / 1048576));
}

consumed($primary, 1500000);
my $gone = $primary->safe_psql('postgres',
	'CREATE TABLE gone (v int4); SELECT pg_current_xact_id()');
$primary->safe_psql('postgres', 'DROP TABLE gone');
consumed($primary, 2500000);
frozen($primary);
ok( -f segment($primary, $gone),
	"the commit log keeps the segment of a writer the identity tree's unfolded versions name"
);
is( $primary->psql('postgres', 'CREATE TABLE gone (v int4); DROP TABLE gone'),
	0,
	"a CREATE of the dropped table's name reads its identity versions' writers"
);
$primary->safe_psql('postgres', 'CHECKPOINT');
consumed($primary, 1000000);
frozen($primary);
my $flushed =
  $primary->safe_psql('postgres', 'SELECT pg_current_wal_flush_lsn()');
$primary->poll_query_until('postgres',
	"SELECT replay_lsn >= '$flushed' FROM pg_stat_replication WHERE application_name = 'frozen_standby'"
) or die 'the standby did not replay the truncation';
ok(!-f segment($primary, $gone),
	"the segment goes once the checkpoint's save folded the versions");
ok(-f segment($standby, $gone),
	'a standby with no restartpoint since keeps it');
$standby->promote;
is($standby->psql('postgres', 'CREATE TABLE gone (v int4)'),
	0, "the promoted standby's CREATE of the name reads the writers' status");

# A committed writer whose versions spilled holds relfrozenxid while they stay
# unfolded: its transaction spills its own rows before it commits, and
# VACUUM's fold of the table fails, a WARNING, so its spilled versions stay.
my $spiller = $node->safe_psql('postgres',
	"CREATE TABLE spilled (k int4, v text); BEGIN; INSERT INTO spilled SELECT g, repeat('s', 100) FROM generate_series(1, 200) g; SELECT count(*) FROM generate_series(1, 100) WHERE doltgres_test_delta(61, 0, 0) = 1; SELECT pg_current_xact_id(); COMMIT"
);
$spiller = (split /\n/, $spiller)[-1];
$node->safe_psql('postgres',
	"SELECT injection_points_attach('doltgres-fold-relation', 'error')");
my ($folding, $folded, $warned) = $node->psql('postgres', 'VACUUM spilled');
like(
	$warned,
	qr/WARNING:  could not fold table "spilled"/,
	"VACUUM's failed fold of the spilled table is a WARNING");
$node->safe_psql('postgres',
	"SELECT injection_points_detach('doltgres-fold-relation')");
is(below('spilled', $spiller),
	't', "a committed writer's spilled versions hold relfrozenxid");
$node->safe_psql('postgres', 'VACUUM spilled');
is(below('spilled', $spiller),
	'f', "relfrozenxid moves past the writer once its spilled versions fold");

# A committed deleter whose versions spilled holds relfrozenxid through its
# spill file's transaction alone: its deletes write no free space map version,
# so its spill holds only row versions.
my $deleter = $node->safe_psql('postgres',
	"CREATE TABLE spilled_deletes (k int4, v text); INSERT INTO spilled_deletes SELECT g, repeat('d', 100) FROM generate_series(1, 200) g; VACUUM spilled_deletes; BEGIN; DELETE FROM spilled_deletes; SELECT count(*) FROM generate_series(1, 100) WHERE doltgres_test_delta(61, 0, 0) = 1; SELECT pg_current_xact_id(); COMMIT"
);
$deleter = (split /\n/, $deleter)[-1];
$node->safe_psql('postgres',
	"SELECT injection_points_attach('doltgres-fold-relation', 'error')");
$node->psql('postgres', 'VACUUM spilled_deletes');
$node->safe_psql('postgres',
	"SELECT injection_points_detach('doltgres-fold-relation')");
is(below('spilled_deletes', $deleter),
	't', "a committed deleter's spilled versions hold relfrozenxid");
$node->safe_psql('postgres', 'VACUUM spilled_deletes');
is(below('spilled_deletes', $deleter),
	'f',
	"relfrozenxid moves past the deleter once its spilled versions fold");

done_testing();
