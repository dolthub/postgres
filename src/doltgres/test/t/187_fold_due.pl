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

# A storage is due a fold only once a writer of it ended past its last
# completed fold, as Doltgrust folds only trees with commits (bugs row 576):
# one holding only a running transaction's versions isn't folded again,
# while it is once its writer commits; an aborted writer's storage whose
# versions the abort left is folded; a prepared transaction's storage is
# folded after its COMMIT PREPARED, after a crash and after a promotion too,
# and a finish folds no storage without unfolded versions and at most once
# one holding another prepared transaction's; and a storage a held snapshot
# keeps from folding is tried at the launcher's pace, not in a loop. Versions
# with no writer xid make their storage due as well (bugs row 585), so an idle
# repository's chunk spills go (bugs row 584).

use strict;
use warnings FATAL => 'all';
use PostgreSQL::Test::Cluster;
use PostgreSQL::Test::Utils;
use Test::More;
use Time::HiRes qw(usleep);

my $node = PostgreSQL::Test::Cluster->new('primary');
$node->init(allows_streaming => 1);
$node->append_conf('postgresql.conf',
	"fold_threshold = 1GB\nfold_timeout = 1s\nmax_prepared_transactions = 4\nlog_min_messages = debug1"
);
$node->start;

# folds counts the fold workers started past an offset, a pass each over a
# database's due storages; each window below leaves only its own storages
# able to fold.
sub folds
{
	my ($from) = @_;
	my $log = slurp_file($node->logfile, $from);
	my @folds = ($log =~ /starting background worker process "fold worker"/g);
	return scalar @folds;
}

# folded waits until a table's base holds a count of rows.
sub folded
{
	my ($database, $table, $rows) = @_;
	$node->poll_query_until($database,
		"SELECT split_part(doltgres_test_base_sizes('$table'), ' ', 2) = '$rows'"
	) or die "$table was never folded";
}

# made makes a database with the test module and a table with a base, which
# the launcher needs to open it.
sub made
{
	my ($database, $table) = @_;
	$node->safe_psql('postgres', "CREATE DATABASE $database");
	$node->safe_psql($database,
		"CREATE EXTENSION doltgres_test; CREATE TABLE $table (k int4); SELECT doltgres_test_fold('$table')"
	);
}


# A running writer's storage is folded once at most, its state's first
# fold; a committed writer's storage is folded, and so is the running
# writer's once it commits.
made('held', 'a');
my $running = $node->background_psql('held');
$running->query_safe('BEGIN; INSERT INTO a SELECT generate_series(1, 100)');
sleep(3);
my $from = -s $node->logfile;
sleep(5);
is(folds($from), 0,
	'a storage holding only a running writer\'s versions isn\'t folded again (row 576)'
);
$running->query_safe('COMMIT');
$running->quit;
folded('held', 'a', 100);
pass('the storage is folded once its writer commits (row 576)');
made('committed', 'b');
$node->safe_psql('committed', 'INSERT INTO b SELECT generate_series(1, 100)');
folded('committed', 'b', 100);
pass('a storage a committed writer wrote is folded');

# An aborted writer's storage comes due when the abort leaves its versions,
# as one past its list's cap of keys does.
made('aborted', 'c');
$from = -s $node->logfile;
$node->safe_psql('aborted',
	'BEGIN; INSERT INTO c SELECT generate_series(1, 70000); ROLLBACK');
$node->wait_for_log(qr/starting background worker process "fold worker"/,
	$from);
pass('an aborted writer\'s storage is folded (row 576)');

# A prepared transaction's storage isn't folded while it is prepared, and is
# folded once after its COMMIT PREPARED, which folds no storage holding no
# unfolded versions; a later finish folds a storage holding another prepared
# transaction's versions at most once besides its own.
made('prepared', 'p');
made('other', 'o');
$node->safe_psql('other', 'INSERT INTO o SELECT generate_series(1, 10)');
folded('other', 'o', 10);
$node->safe_psql('prepared',
	"BEGIN; INSERT INTO p SELECT generate_series(1, 100); PREPARE TRANSACTION 'p1'"
);
sleep(3);
$from = -s $node->logfile;
sleep(4);
is(folds($from), 0,
	'a prepared transaction\'s storage isn\'t folded while it is prepared (row 576)'
);
$from = -s $node->logfile;
$node->safe_psql('prepared', "COMMIT PREPARED 'p1'");
folded('prepared', 'p', 100);
sleep(3);
is(folds($from), 1,
	'COMMIT PREPARED folds its storage once and no storage without unfolded versions (row 576)'
);
$node->safe_psql('prepared', 'CREATE TABLE z (k int4)');
$node->safe_psql('prepared', "SELECT doltgres_test_fold('z')");
$node->safe_psql('prepared',
	"BEGIN; INSERT INTO z SELECT generate_series(1, 10); PREPARE TRANSACTION 'z1'"
);
made('another', 'q');
$node->safe_psql('another',
	"BEGIN; INSERT INTO q SELECT generate_series(1, 100); PREPARE TRANSACTION 'q1'"
);
sleep(3);
$from = -s $node->logfile;
$node->safe_psql('prepared', "COMMIT PREPARED 'z1'");
folded('prepared', 'z', 10);
sleep(3);
cmp_ok(folds($from), '<=', 2,
	'a finish folds a storage holding another prepared transaction\'s versions at most once (row 576)'
);
$node->safe_psql('another', "ROLLBACK PREPARED 'q1'");

# Across a crash, whose replay rebuilds the delta.
$node->safe_psql('prepared', "CREATE TABLE r (k int4)");
$node->safe_psql('prepared', "SELECT doltgres_test_fold('r')");
$node->safe_psql('prepared',
	"BEGIN; INSERT INTO r SELECT generate_series(1, 50); PREPARE TRANSACTION 'r1'"
);
$node->stop('immediate');
$node->start;
sleep(3);
$node->safe_psql('prepared', "COMMIT PREPARED 'r1'");
$node->poll_query_until('prepared',
	"SELECT split_part(doltgres_test_base_sizes('r'), ' ', 2) = '50'")
  or die
  'the prepared transaction\'s storage was never folded after a restart';
pass(
	'a prepared transaction\'s storage is folded after a restart and its COMMIT PREPARED (row 576)'
);

# A held snapshot keeps a committed storage from folding; it is tried at
# the launcher's pace, about once a second, not in a loop.
made('horizon', 'h');
my $snapshot = $node->background_psql('horizon');
$snapshot->query_safe(
	'BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT count(*) FROM h');
$node->safe_psql('horizon', 'INSERT INTO h SELECT generate_series(1, 100)');
sleep(2);
$from = -s $node->logfile;
sleep(5);
cmp_ok(folds($from), '<=', 7,
	'a storage a snapshot holds back is folded at the launcher\'s pace (row 576)'
);
$snapshot->query_safe('COMMIT');
$snapshot->quit;

# Versions with no writer xid, a VACUUM's given-back tuple ids, are folded
# with no transaction end to mark their storage (bugs row 585): a logged
# storage's once its fold point passes their record, and an unlogged one's,
# whose versions have no record, by a fold that reads their count, after
# which it isn't due again.
made('vacuumed', 'v');
$node->safe_psql('vacuumed',
	'INSERT INTO v SELECT generate_series(1, 100); DELETE FROM v WHERE k <= 50'
);
folded('vacuumed', 'v', 50);
sleep(2);
$from = -s $node->logfile;
$node->safe_psql('vacuumed', 'VACUUM v');
$node->wait_for_log(qr/starting background worker process "fold worker"/,
	$from);
pass('a VACUUM\'s versions with no writer xid are folded (row 585)');
$node->safe_psql('vacuumed', 'CREATE UNLOGGED TABLE u (k int4)');
$node->safe_psql('vacuumed', "SELECT doltgres_test_fold('u')");
$node->safe_psql('vacuumed',
	'INSERT INTO u SELECT generate_series(1, 100); DELETE FROM u WHERE k <= 50'
);
folded('vacuumed', 'u', 50);
sleep(2);
$from = -s $node->logfile;
$node->safe_psql('vacuumed', 'VACUUM u');
$node->wait_for_log(qr/starting background worker process "fold worker"/,
	$from);
pass('an unlogged storage\'s versions with no writer xid are folded (row 585)'
);
sleep(3);
$from = -s $node->logfile;
sleep(4);
is(folds($from), 0,
	'an unlogged storage isn\'t due again once its versions with no writer xid are folded (row 585)'
);

# An idle repository's chunk spills go: a committed insert's chunk spills are
# taken out once no storage of the repository holds a version unfolded past
# its commit, which a VACUUM's versions with no writer xid no longer keep
# (bugs row 584).
made('idle', 'w');
$node->safe_psql('idle',
	'INSERT INTO w SELECT generate_series(1, 100); DELETE FROM w WHERE k <= 50'
);
folded('idle', 'w', 50);
$node->safe_psql('idle', 'VACUUM w');
$node->safe_psql(
	'idle', q{
CREATE TABLE source_spilled (v text);
INSERT INTO source_spilled SELECT string_agg(md5(i || '-' || j), '' ORDER BY j) FROM generate_series(1, 300) i, generate_series(1, 250) j GROUP BY i;
CREATE TABLE spilled (v text STORAGE PLAIN);
SELECT doltgres_test_fold('spilled');
SELECT count(*) FROM doltgres_test_insert('spilled', 'source_spilled', true, 0);
});
folded('idle', 'spilled', 300);
my $chunks =
  "SELECT count(*) FROM pg_ls_dir('pg_versioned/' || (SELECT oid FROM pg_database WHERE datname = 'idle') || '/delta/spill', true, false) f WHERE f LIKE 'chunks-%'";
my $chunks_left;
for (1 .. $PostgreSQL::Test::Utils::timeout_default)
{
	$node->safe_psql('idle', 'CHECKPOINT; CHECKPOINT');
	$chunks_left = $node->safe_psql('idle', $chunks);
	last if $chunks_left eq '0';
	sleep(1);
}
is($chunks_left, '0',
	'an idle repository\'s chunk spills are taken out (row 584)');

# A later prepare on the same storage doesn't hide an earlier prepared
# transaction's finish: P1's versions, which a fold kept with nothing else
# to apply, fold after P1 commits though P2 prepares on the storage before
# any fold, held off by a long fold_timeout between the two.
made('twice', 't');
$node->safe_psql('twice',
	"BEGIN; INSERT INTO t SELECT generate_series(1, 50); PREPARE TRANSACTION 'p1'"
);
$node->safe_psql('twice', "SELECT doltgres_test_fold('t')");
$node->safe_psql('twice',
	"ALTER SYSTEM SET fold_timeout = '3600s'; SELECT pg_reload_conf()");
sleep(2);
$node->safe_psql('twice', "COMMIT PREPARED 'p1'");
$node->safe_psql('twice',
	"BEGIN; INSERT INTO t SELECT generate_series(51, 60); PREPARE TRANSACTION 'p2'"
);
$node->safe_psql('twice',
	'ALTER SYSTEM RESET fold_timeout; SELECT pg_reload_conf()');
folded('twice', 't', 50);
pass(
	'a later prepare on a storage doesn\'t hide an earlier prepared transaction\'s finish (row 576)'
);
$node->safe_psql('twice', "ROLLBACK PREPARED 'p2'");

# A pool full of states holding unfolded versions folds one to make room
# (bugs row 582), on a node of its own so only it competes for the pool:
# with no fold due by its timeout, a make of every slot the pool has asks the
# launcher, which folds the dirty storage, and the make then takes its slot;
# another session holds its table through the checkpoint, whose asked fold
# would otherwise fold it first. On a second node a transaction holding
# AccessExclusive on the dirty storage's table keeps the asked fold from
# cleaning it, so a make of every slot ends in the pool's refusal after one
# round, never waiting on.
my $pool = PostgreSQL::Test::Cluster->new('pool');
$pool->init;
$pool->append_conf('postgresql.conf',
	"fold_threshold = 1GB\nfold_timeout = 3600s");
$pool->start;
$pool->safe_psql('postgres',
	"CREATE EXTENSION doltgres_test; CREATE TABLE d (k int4); SELECT doltgres_test_fold('d')"
);
$pool->safe_psql('postgres', 'INSERT INTO d SELECT generate_series(1, 100)');
my $holding = $pool->background_psql('postgres');
$holding->query_safe('BEGIN; LOCK TABLE d IN ACCESS EXCLUSIVE MODE');
$pool->safe_psql('postgres', 'CHECKPOINT');
sleep(2);
$holding->query_safe('ROLLBACK');
$holding->quit;
my $count =
  $pool->safe_psql('postgres', 'SELECT doltgres_test_relation_locks()');
$pool->safe_psql('postgres', "SELECT doltgres_test_states(900582, $count)");
is( $pool->safe_psql(
		'postgres',
		"SELECT split_part(doltgres_test_base_sizes('d'), ' ', 2)"),
	'100',
	'a pool full of dirty states folds one to make room (row 582)');
$pool->stop;
my $locked = PostgreSQL::Test::Cluster->new('locked');
$locked->init;
$locked->append_conf('postgresql.conf',
	"fold_threshold = 1GB\nfold_timeout = 3600s");
$locked->start;
$locked->safe_psql('postgres',
	"CREATE EXTENSION doltgres_test; CREATE TABLE d (k int4); SELECT doltgres_test_fold('d')"
);
$locked->safe_psql('postgres',
	'INSERT INTO d SELECT generate_series(1, 100)');
my $locking = $locked->background_psql('postgres');
$locking->query_safe('BEGIN; LOCK TABLE d IN ACCESS EXCLUSIVE MODE');
$locked->safe_psql('postgres', 'CHECKPOINT');
my ($ret, $stdout, $stderr) = $locked->psql(
	'postgres',
	"SELECT doltgres_test_states(900583, $count)",
	extra_params => [ '-v', 'VERBOSITY=verbose' ]);
like(
	$stderr,
	qr/ERROR:  53200: out of shared memory/,
	"a make whose asked fold can clean nothing ends in the pool's refusal after one round (row 582)"
);
$locking->query_safe('ROLLBACK');
$locking->quit;
$locked->stop;

# After a promotion: a standby's prepared transaction is folded once the
# promoted server commits it.
$node->safe_psql('prepared', "CREATE TABLE s (k int4)");
$node->safe_psql('prepared', "SELECT doltgres_test_fold('s')");
$node->safe_psql('prepared',
	"BEGIN; INSERT INTO s SELECT generate_series(1, 50); PREPARE TRANSACTION 's1'"
);
$node->backup('base');
my $standby = PostgreSQL::Test::Cluster->new('standby');
$standby->init_from_backup($node, 'base', has_streaming => 1);
$standby->start;
$node->wait_for_replay_catchup($standby);
$node->stop;
$standby->promote;
$standby->safe_psql('prepared', "COMMIT PREPARED 's1'");
$standby->poll_query_until('prepared',
	"SELECT split_part(doltgres_test_base_sizes('s'), ' ', 2) = '50'")
  or die
  'the prepared transaction\'s storage was never folded after a promotion';
pass(
	'a prepared transaction\'s storage is folded after a promotion and its COMMIT PREPARED (row 576)'
);
$standby->stop;

done_testing();
