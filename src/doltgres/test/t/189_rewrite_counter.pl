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

# A rewrite carries the rows its fold can't apply into the new storage with
# their tuple ids, and raises the new storage's counter past them (bugs row
# 594): with a transaction held open from before the rows were written, so
# the rewrites of a primary key's add and drop carry them, the next insert
# takes a tuple id no live row holds, and so does one after a crash right
# after the rewrites, whose redo replays the carried rows, and one after a
# checkpoint and then a crash, which replays none of them.

use strict;
use warnings FATAL => 'all';
use PostgreSQL::Test::Cluster;
use PostgreSQL::Test::Utils;
use Test::More;

my $node = PostgreSQL::Test::Cluster->new('rewrite_counter');
$node->init;
$node->append_conf('postgresql.conf', 'autovacuum = off');
$node->start;

# carried makes a table of four rows while a transaction stays open, adds
# and drops its primary key, and returns the open transaction's session.
sub carried
{
	my ($table) = @_;
	my $holder = $node->background_psql('postgres');
	$holder->query_safe('BEGIN; SELECT pg_current_xact_id()');
	$node->safe_psql(
		'postgres', qq{
CREATE TABLE $table (k int4, v text);
INSERT INTO $table SELECT g, 'v' || g FROM generate_series(1, 4) g;
ALTER TABLE $table ADD PRIMARY KEY (k);
ALTER TABLE $table DROP CONSTRAINT ${table}_pkey;
});
	return $holder;
}

my $holder = carried('carried');
$node->safe_psql('postgres', "INSERT INTO carried VALUES (5, 'v5')");
is( $node->safe_psql(
		'postgres', 'SELECT count(*), count(DISTINCT ctid) FROM carried'),
	'5|5',
	'an insert after a rewrite carried the rows takes a tuple id no live row holds'
);
$holder->quit;

$holder = carried('crashed');
$node->stop('immediate');
eval { $holder->quit };
$node->start;
$node->safe_psql('postgres', "INSERT INTO crashed VALUES (5, 'v5')");
is( $node->safe_psql(
		'postgres', 'SELECT count(*), count(DISTINCT ctid) FROM crashed'),
	'5|5',
	"after a crash the redone carry's rows keep their tuple ids from the next insert"
);

$holder = carried('checkpointed');
$node->safe_psql('postgres', 'CHECKPOINT');
$node->stop('immediate');
eval { $holder->quit };
$node->start;
$node->safe_psql('postgres', "INSERT INTO checkpointed VALUES (5, 'v5')");
is( $node->safe_psql(
		'postgres', 'SELECT count(*), count(DISTINCT ctid) FROM checkpointed'
	),
	'5|5',
	"after a checkpoint and a crash the carry's rows keep their tuple ids from the next insert"
);

done_testing();
