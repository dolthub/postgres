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

# A spill whose listing fails after its take-out leaves its file in its
# owner's slot, and its owner's abort does no listing (bugs row 484): no other
# session waits on it while the owner idles, a fold and a checkpoint pass it
# with every row read once, and the owner lists it at its next commit or its
# exit.

use strict;
use warnings FATAL => 'all';
use PostgreSQL::Test::Cluster;
use PostgreSQL::Test::Utils;
use Test::More;

if ($ENV{enable_injection_points} ne 'yes')
{
	plan skip_all => 'Injection points not supported by this build';
}

my $node = PostgreSQL::Test::Cluster->new('left_pend');
$node->init;
$node->append_conf('postgresql.conf', "fold_threshold = 1GB\nfold_timeout = 3600s");
$node->start;
$node->safe_psql('postgres', 'CREATE EXTENSION injection_points; CREATE EXTENSION doltgres_test');

# keyed is a statement run through doltgres_test_write, which spills its
# transaction's versions of the table.
sub keyed
{
	my ($table, $sql) = @_;
	$sql =~ s/'/''/g;
	return "SELECT doltgres_test_write('$table', true, '$sql')";
}

# counted is a table's count of rows, read by another session that waits on
# nothing for long.
sub counted
{
	my ($table) = @_;
	return $node->safe_psql('postgres',
		"SET statement_timeout = '10s'; SELECT count(*) FROM doltgres_test_scan('$table', false, -1)");
}

# left runs, in a session it answers, a committed insert of 3,000 rows, then a
# transaction that writes 3,000 more and 2,000 after them in a write that
# spills them all and fails at its listing, then rolls the transaction back,
# so the spill's file stays in the session's slot.
sub left
{
	my ($table) = @_;
	$node->safe_psql('postgres', "CREATE TABLE $table (k int4 PRIMARY KEY, v text)");
	$node->safe_psql('postgres',
		"INSERT INTO $table SELECT i, repeat(md5(i::text), 31) FROM generate_series(1, 3000) i");
	my $session = $node->background_psql('postgres', on_error_stop => 0);
	$session->query_safe('BEGIN');
	$session->query_safe(
		"INSERT INTO $table SELECT i, repeat(md5(i::text), 31) FROM generate_series(3001, 6000) i");
	$session->query_safe(
		"SELECT injection_points_set_local(); SELECT injection_points_attach('doltgres-spill-linking', 'error')");
	$session->query(
		keyed($table, "INSERT INTO $table SELECT i, repeat(md5(i::text), 31) FROM generate_series(6001, 8000) i"));
	like($session->{stderr}, qr/doltgres-spill-linking/, "$table: the spill's listing fails");
	$session->{stderr} = '';
	$session->query_safe('ROLLBACK');
	$session->query_safe("SELECT injection_points_detach('doltgres-spill-linking')");
	return $session;
}

# The owner idles with its pend: readers wait on nothing, a fold and a
# checkpoint pass it, and its next commit lists it.
my $owner = left('idle');
is(counted('idle'), '3000', 'a reader reads every row once while the owner idles with its pend');
$node->safe_psql('postgres', "SELECT doltgres_test_fold('idle')");
$node->safe_psql('postgres', 'CHECKPOINT');
is(counted('idle'), '3000', 'a fold and a checkpoint pass the left pend, every row read once');
$owner->query_safe('BEGIN; SELECT 1; COMMIT');
is(counted('idle'), '3000', "the owner's next commit lists its pend, every row read once");
$node->safe_psql('postgres', "SELECT doltgres_test_fold('idle')");
is(counted('idle'), '3000', 'a fold after the listing reads every row once');
$owner->quit;

# The owner exits with its pend, which its exit lists.
my $exiting = left('exited');
$exiting->quit;
is(counted('exited'), '3000', "the owner's exit lists its pend, every row read once");
$node->safe_psql('postgres', "SELECT doltgres_test_fold('exited')");
is(counted('exited'), '3000', 'a fold after the exit reads every row once');

# A pend a savepoint's failed listing leaves holds its parent's versions too:
# after ROLLBACK TO SAVEPOINT, the transaction's commit lists it before its
# commit record, so a fold applies it and every row the parent wrote reads
# once.
$node->safe_psql('postgres', 'CREATE TABLE saved (k int4 PRIMARY KEY, v text)');
$node->safe_psql('postgres',
	"INSERT INTO saved SELECT i, repeat(md5(i::text), 31) FROM generate_series(1, 3000) i");
my $saving = $node->background_psql('postgres', on_error_stop => 0);
$saving->query_safe('BEGIN');
$saving->query_safe("INSERT INTO saved SELECT i, repeat(md5(i::text), 31) FROM generate_series(3001, 6000) i");
$saving->query_safe('SAVEPOINT s');
$saving->query_safe(
	"SELECT injection_points_set_local(); SELECT injection_points_attach('doltgres-spill-linking', 'error')");
$saving->query(
	keyed('saved', "INSERT INTO saved SELECT i, repeat(md5(i::text), 31) FROM generate_series(6001, 8000) i"));
like($saving->{stderr}, qr/doltgres-spill-linking/, "the savepoint's spill's listing fails");
$saving->{stderr} = '';
$saving->query_safe('ROLLBACK TO SAVEPOINT s');
$saving->query_safe("SELECT injection_points_detach('doltgres-spill-linking')");
$saving->query_safe('COMMIT');
$saving->quit;
is(counted('saved'), '6000', "the commit lists the savepoint's pend, every row the parent wrote read once");
$node->safe_psql('postgres', "SELECT doltgres_test_fold('saved')");
is(counted('saved'), '6000', "a fold after the commit applies the listed pend's rows once");

# A spill whose take-out an error stops after its pend, with the manifest's
# read failing too: its abort does no listing, so no error is raised inside the
# abort (bugs row 484's double abort), and the session goes on.
$node->safe_psql('postgres', 'CREATE TABLE stopped (k int4 PRIMARY KEY, v text)');
$node->safe_psql('postgres',
	"INSERT INTO stopped SELECT i, repeat(md5(i::text), 31) FROM generate_series(1, 3000) i");
my $stopping = $node->background_psql('postgres', on_error_stop => 0);
$stopping->query_safe('BEGIN');
$stopping->query_safe(
	"INSERT INTO stopped SELECT i, repeat(md5(i::text), 31) FROM generate_series(3001, 6000) i");
$stopping->query_safe(
	"SELECT injection_points_set_local(); SELECT injection_points_attach('doltgres-spill-pended', 'error'); "
	  . "SELECT injection_points_attach('doltgres-spill-manifest-read', 'error')");
$stopping->query(
	keyed('stopped', "INSERT INTO stopped SELECT i, repeat(md5(i::text), 31) FROM generate_series(6001, 8000) i"));
like($stopping->{stderr}, qr/doltgres-spill-pended/, "the spill's take-out is stopped after its pend");
$stopping->{stderr} = '';
$stopping->query('ROLLBACK');
is($stopping->{stderr}, '', 'the abort raises nothing');
$stopping->query_safe(
	"SELECT injection_points_detach('doltgres-spill-pended'); SELECT injection_points_detach('doltgres-spill-manifest-read')"
);
is($stopping->query_safe('SELECT 1'), '1', 'the session goes on after the abort');
$stopping->quit;
is(counted('stopped'), '3000', 'every committed row reads once after the stopped spill');

# A failed allocation in an abort's prune is a WARNING with 53200 and the
# step's context, at a ROLLBACK and at a ROLLBACK TO SAVEPOINT: the abort ends
# once without an error, the session's next statements are served, and a fold
# after them reads every committed row once (bugs row 484, H11).
$node->safe_psql('postgres', 'CREATE TABLE starved (k int4 PRIMARY KEY, v text)');
my $starving = $node->background_psql('postgres', on_error_stop => 0);
$starving->query_safe('\set VERBOSITY verbose');
$starving->query_safe("SELECT injection_points_set_local(); "
	  . "SELECT injection_points_attach('doltgres-written-prune-out-of-memory', 'notice')");
is($starving->query("BEGIN; INSERT INTO starved VALUES (1, 'rolled back'); ROLLBACK;\n\\echo :ERROR"),
	'false', 'a ROLLBACK whose prune runs out of memory ends without an error');
like(
	$starving->{stderr},
	qr/WARNING:  53200: taking back an aborted transaction's versions: out of memory/,
	"the prune's failed allocation is a WARNING");
$starving->{stderr} = '';
is( $starving->query(
		"BEGIN; INSERT INTO starved VALUES (2, 'kept'); SAVEPOINT s; INSERT INTO starved VALUES (3, 'rolled back'); "
		  . "ROLLBACK TO SAVEPOINT s;\n\\echo :ERROR"),
	'false',
	'a ROLLBACK TO SAVEPOINT whose prune runs out of memory ends without an error');
like(
	$starving->{stderr},
	qr/WARNING:  53200: taking back an aborted subtransaction's versions: out of memory/,
	"the subtransaction's prune's failed allocation is a WARNING");
$starving->{stderr} = '';
$starving->query_safe('COMMIT');
$starving->query_safe("SELECT injection_points_detach('doltgres-written-prune-out-of-memory')");
is($starving->query_safe('SELECT string_agg(k::text, \',\' ORDER BY k) FROM starved'),
	'2', "the session's next statement reads the committed row alone");
$starving->quit;
$node->safe_psql('postgres', "SELECT doltgres_test_fold('starved')");
is(counted('starved'), '1', 'a fold after the failed prunes reads every committed row once');
unlike(slurp_file($node->logfile), qr/AbortTransaction while in|TRAP/, 'no double abort');

$node->stop;
$node->start;
is(counted('idle') . '|' . counted('exited') . '|' . counted('stopped'),
	'3000|3000|3000', 'every table reads every row once after a restart');
$node->stop;

# An aborted transaction's free space map spill left in its owner's slot past
# a fold of its table, then listed by the owner's next commit, passes at the
# abort's end on a primary and on its standby alike: both read every block's
# entry in the table's free space map tree the same (bugs row 484's ABORTED,
# from the abort's registration on the primary and the abort's redo on the
# standby).
my $primary = PostgreSQL::Test::Cluster->new('left_pend_primary');
$primary->init(allows_streaming => 1);
$primary->append_conf('postgresql.conf',
	"delta_memory = 4MB\nfold_threshold = 1GB\nfold_timeout = 3600s\nmax_parallel_workers_per_gather = 0");
$primary->start;
$primary->safe_psql('postgres',
	'CREATE EXTENSION injection_points; CREATE EXTENSION doltgres_test; '
	  . 'CREATE TABLE spaced (k int4, v text); '
	  . "INSERT INTO spaced SELECT i, repeat(md5(i::text), 47) FROM generate_series(1, 200) i");
$primary->backup('left_pend_backup');
my $standby = PostgreSQL::Test::Cluster->new('left_pend_standby');
$standby->init_from_backup($primary, 'left_pend_backup', has_streaming => 1);
$standby->append_conf('postgresql.conf', "delta_memory = 4MB\nmax_parallel_workers_per_gather = 0");
$standby->start;

# spilled lists the spill files of the postgres database's repository whose
# names say a kind and a transaction's xid.
sub spilled
{
	my ($kind, $xid) = @_;
	return $primary->safe_psql('postgres',
		"SELECT count(*) FROM pg_ls_dir('pg_versioned/' || (SELECT oid FROM pg_database WHERE datname = 'postgres') "
		  . "|| '/delta/spill', true, false) f WHERE f LIKE '$kind-%-$xid-%'");
}

my $aborting = $primary->background_psql('postgres', on_error_stop => 0);
$aborting->query_safe('BEGIN');
my $xid = $aborting->query_safe('SELECT txid_current()');
$aborting->query_safe(
	"SELECT injection_points_set_local(); SELECT injection_points_attach('doltgres-spill-pended', 'wait')");
$aborting->query_until(qr/inserting/,
	"\\echo inserting\nINSERT INTO spaced SELECT i, repeat(md5(i::text), 47) FROM generate_series(1, 20000) i;\n");
my $free_pended = 0;
my $free_files = 0;
for my $turn (1 .. 200)
{
	$primary->wait_for_event('client backend', 'doltgres-spill-pended');
	my $files = spilled('free', $xid);
	if ($files > $free_files)
	{
		$primary->safe_psql('postgres', "SELECT injection_points_attach('doltgres-spill-linking', 'error')");
		$free_pended = 1;
	}
	$free_files = $files;
	$primary->safe_psql('postgres', "SELECT injection_points_wakeup('doltgres-spill-pended')");
	last if $free_pended;
}
ok($free_pended, "the aborting transaction's free space map spill reaches its pend");
$aborting->query('SELECT 1');
like($aborting->{stderr}, qr/doltgres-spill-linking/, "the free space map spill's listing fails");
$aborting->{stderr} = '';
$aborting->query_safe('ROLLBACK');
$primary->safe_psql('postgres',
	"SELECT injection_points_detach('doltgres-spill-pended'); SELECT injection_points_detach('doltgres-spill-linking')");
$primary->safe_psql('postgres', "SELECT doltgres_test_fold('spaced')");
$primary->wait_for_catchup($standby);
$aborting->query_safe('BEGIN; SELECT 1; COMMIT');
$aborting->quit;
$primary->wait_for_catchup($standby);
my $blocks = $primary->safe_psql('postgres', "SELECT pg_relation_size('spaced') / 8192");
my $space =
  "SELECT count(*) FILTER (WHERE e <> 'none') || ' ' || md5(string_agg(b || '=' || e, ' ' ORDER BY b)) "
  . "FROM (SELECT b, doltgres_test_free_space('spaced', b) e FROM generate_series(0, $blocks - 1) b) s";
my $primary_space = $primary->safe_psql('postgres', $space);
note("blocks with an entry, and the entries' digest: $primary_space");
cmp_ok((split / /, $primary_space)[0], '>', 40, "the primary reads the aborted transaction's free space map entries");
is($standby->safe_psql('postgres', $space),
	$primary_space,
	"a standby reads an aborted transaction's late-listed free space map spill as its primary does");
$standby->stop;
$primary->stop;

done_testing();
