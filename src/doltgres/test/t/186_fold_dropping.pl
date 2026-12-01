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

# A fold waits out another fold's window between its install and the end of its
# drop (bugs row 579): with a fold worker held after installing the base of a
# rolled-back insert's storage, before it drops what it folded, a client's fold
# of the storage waits, and it finishes once the worker's drop has; a streaming
# standby replays both folds and reaches the primary's roots.

use strict;
use warnings FATAL => 'all';
use PostgreSQL::Test::Cluster;
use PostgreSQL::Test::Utils;
use Test::More;

if ($ENV{enable_injection_points} ne 'yes')
{
	plan skip_all => 'Injection points not supported by this build';
}

my $node = PostgreSQL::Test::Cluster->new('fold_dropping');
$node->init(allows_streaming => 1);
$node->append_conf('postgresql.conf', 'autovacuum = off');
$node->start;
$node->safe_psql('postgres',
	'CREATE EXTENSION injection_points; CREATE EXTENSION doltgres_test');
$node->backup('backup');
my $standby = PostgreSQL::Test::Cluster->new('fold_dropping_standby');
$standby->init_from_backup($node, 'backup', has_streaming => 1);
$standby->start;

$node->safe_psql('postgres',
	'CREATE TABLE rolled (k int4, v text) WITH (fillfactor = 10)');
$node->safe_psql('postgres',
	"SELECT injection_points_attach('doltgres-fold-installed', 'wait')");
$node->safe_psql('postgres',
	"BEGIN; INSERT INTO rolled SELECT k, 'v' || k FROM generate_series(1, 20000) k; ROLLBACK"
);
$node->poll_query_until('postgres',
	"SELECT count(*) > 0 FROM pg_stat_activity WHERE backend_type = 'fold worker' AND wait_event = 'doltgres-fold-installed'"
) or die 'the fold worker never installed';
$node->safe_psql('postgres',
	"SELECT injection_points_detach('doltgres-fold-installed')");
my $folder = $node->background_psql('postgres');
my $pid = $folder->query_safe('SELECT pg_backend_pid()');
$folder->query_until(qr/start/,
	"\\echo start\nSELECT doltgres_test_fold('rolled');\n");
$node->poll_query_until('postgres',
	"SELECT wait_event = 'Extension' FROM pg_stat_activity WHERE pid = $pid AND state = 'active'"
) or die 'the client fold never waited';
is( $node->safe_psql(
		'postgres', "SELECT state FROM pg_stat_activity WHERE pid = $pid"),
	'active',
	"a fold waits while another fold is between its install and its drop");
$node->safe_psql('postgres',
	"SELECT injection_points_wakeup('doltgres-fold-installed')");
$node->poll_query_until('postgres',
	"SELECT state = 'idle' FROM pg_stat_activity WHERE pid = $pid")
  or die 'the client fold never finished';
$folder->quit;
pass("the waiting fold finishes once the other fold's drop has");
$node->safe_psql('postgres', "SELECT doltgres_test_fold('rolled')");
$node->wait_for_replay_catchup($standby);
is($standby->safe_psql('postgres', 'SELECT 1'),
	'1', "the standby replays both folds and reaches the primary's roots");

done_testing();
