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

# A fold worker's transaction is marked as lazy VACUUM marks its own (bugs row
# 482), so a fold held after its snapshot keeps no other backend's prune below
# its xmin, whether it folds a table's storage or an expression index's: on a
# full block whose first update committed after the fold's snapshot, the next
# update prunes the block and takes (0,8), as with no fold running. The rows'
# commit past a small fold_threshold starts a fold worker, which folds the
# largest storage first, the expression index's twice-wide entries over its
# table.

use strict;
use warnings FATAL => 'all';
use PostgreSQL::Test::Cluster;
use PostgreSQL::Test::Utils;
use Test::More;

if ($ENV{enable_injection_points} ne 'yes')
{
	plan skip_all => 'Injection points not supported by this build';
}

my $node = PostgreSQL::Test::Cluster->new('fold_prune');
$node->init;
$node->append_conf('postgresql.conf', 'autovacuum = off');
$node->start;
$node->safe_psql('postgres', 'CREATE EXTENSION injection_points');
for my $storage ('table', 'expression index')
{
	my $table = $storage eq 'table' ? 'fold_held' : 'fold_held_lower';
	my $held = $storage eq 'table' ? $table : "${table}_lower";
	$node->safe_psql('postgres',
		"CREATE TABLE $table (k int4 PRIMARY KEY, v text)");
	$node->safe_psql('postgres',
		"CREATE INDEX ${table}_lower ON $table ((lower(v) || v))")
	  if $storage ne 'table';
	$node->safe_psql('postgres',
		"SELECT injection_points_attach('doltgres-fold-relation', 'wait'); ALTER SYSTEM SET fold_threshold = '16kB'; SELECT pg_reload_conf()"
	);
	$node->safe_psql('postgres',
		"INSERT INTO $table SELECT k, repeat('x', 1000) FROM generate_series(1, 32) k"
	);
	$node->poll_query_until('postgres',
		"SELECT count(*) > 0 FROM pg_locks l JOIN pg_stat_activity a USING (pid) WHERE a.backend_type = 'fold worker' AND a.wait_event = 'doltgres-fold-relation' AND l.relation = '$held'::regclass"
	) or die "no fold of the $storage is held";
	$node->safe_psql('postgres',
		"UPDATE $table SET v = repeat('y', 1000) WHERE k = 1");
	$node->safe_psql('postgres',
		"UPDATE $table SET v = repeat('z', 1000) WHERE k = 3");
	like(
		$node->safe_psql(
			'postgres',
			"SELECT string_agg(ctid::text, ' ' ORDER BY ctid) FROM $table"),
		qr/^\(0,2\) \(0,4\) .*\(0,8\) /,
		"a fold of the ${storage}'s storage held after its snapshot leaves the next update's prune alone"
	);
	$node->safe_psql('postgres',
		"ALTER SYSTEM RESET fold_threshold; SELECT pg_reload_conf(); SELECT injection_points_detach('doltgres-fold-relation'); SELECT injection_points_wakeup('doltgres-fold-relation')"
	);
	$node->poll_query_until('postgres',
		"SELECT count(*) = 0 FROM pg_stat_activity WHERE wait_event = 'doltgres-fold-relation'"
	) or die 'a fold is still held';
}

done_testing();
