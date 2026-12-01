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

# A move's carried takes keep their tuple ids across a checkpoint taken after
# the move logged them and before it returns, and a crash that restarts past
# those records (bugs row 603): the new storage has no free space run, so the
# start moves its counter past the takes its spill files hold, and inserts
# after the crash take no tuple id an aborted insert's carried take holds.

use strict;
use warnings FATAL => 'all';
use PostgreSQL::Test::Cluster;
use PostgreSQL::Test::Utils;
use Test::More;

if ($ENV{enable_injection_points} ne 'yes')
{
	plan skip_all => 'Injection points not supported by this build';
}

my $node = PostgreSQL::Test::Cluster->new('move_checkpoint');
$node->init;
$node->append_conf('postgresql.conf',
	"fold_threshold = 1GB\nfold_timeout = 3600s\nautovacuum = off\nallow_in_place_tablespaces = on"
);
$node->start;
if (!$node->check_extension('injection_points'))
{
	plan skip_all => 'Extension injection_points not installed';
}
$node->safe_psql('postgres',
	"CREATE EXTENSION injection_points; CREATE EXTENSION doltgres_test; CREATE TABLESPACE moved LOCATION ''"
);

# The table gets 100 folded rows; then, under a snapshot held from before
# them, 50 committed rows and an aborted insert of 250 past them, whose takes
# reach (3,40).
$node->safe_psql('postgres',
	"CREATE TABLE w (id int4, v text); INSERT INTO w SELECT g, repeat('x', 30) FROM generate_series(1, 100) g; SELECT doltgres_test_fold('w')"
);
my $held = $node->background_psql('postgres');
$held->query_safe(
	'BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT count(*) FROM pg_class');
$node->safe_psql('postgres',
	"INSERT INTO w SELECT g, repeat('w', 30) FROM generate_series(101, 150) g"
);
$node->safe_psql('postgres',
	"BEGIN; INSERT INTO w SELECT g, repeat('y', 30) FROM generate_series(151, 400) g; ROLLBACK"
);

$node->safe_psql('postgres',
	"SELECT injection_points_attach('doltgres-move-carried', 'wait')");
my $move = $node->background_psql('postgres');
$move->query_until(qr/started/,
	"\\echo started\nALTER TABLE w SET TABLESPACE moved;\n");
$node->wait_for_event('client backend', 'doltgres-move-carried');
$node->safe_psql('postgres', 'CHECKPOINT');
$node->safe_psql('postgres',
	"SELECT injection_points_detach('doltgres-move-carried'); SELECT injection_points_wakeup('doltgres-move-carried')"
);
$move->quit;
$held->quit;
$node->stop('immediate');
$node->start;

$node->safe_psql('postgres',
	"INSERT INTO w SELECT -g, 'after' FROM generate_series(1, 300) g");
is( $node->safe_psql(
		'postgres',
		"SELECT bool_and(ctid > '(3,40)'::tid) FILTER (WHERE id < 0) AND count(*) = count(DISTINCT ctid) FROM w"
	),
	't',
	"inserts after a crash past a checkpoint taken inside the move take no carried take's tuple id"
);

done_testing();
