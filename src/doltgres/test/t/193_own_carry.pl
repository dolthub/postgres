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

# A rewrite carries the rewriting transaction's own rows into the new storage
# and raises its counter past each one's tuple id (bugs row 606): with the
# transaction's rows spilled, the primary key's add carries them with no take
# of theirs in the new storage, so its drop carries them again on their tuple
# ids alone, and the transaction's inserts after it take no tuple id a row
# holds.

use strict;
use warnings FATAL => 'all';
use PostgreSQL::Test::Cluster;
use PostgreSQL::Test::Utils;
use Test::More;

my $node = PostgreSQL::Test::Cluster->new('own_carry');
$node->init;
$node->append_conf('postgresql.conf', "autovacuum = off\ndelta_memory = 1MB");
$node->start;

$node->safe_psql('postgres',
	"CREATE TABLE owned (id int4, v text); INSERT INTO owned VALUES (1, 'a')"
);
is( $node->safe_psql(
		'postgres', q{
BEGIN;
INSERT INTO owned SELECT g, repeat('s', 30) FROM generate_series(2, 5000) g;
ALTER TABLE owned ADD PRIMARY KEY (id);
ALTER TABLE owned DROP CONSTRAINT owned_pkey;
INSERT INTO owned SELECT -g, 'n' FROM generate_series(1, 500) g;
SELECT count(*) - count(DISTINCT ctid) FROM owned;
COMMIT;
}),
	'0',
	"the transaction's inserts after rewrites that carried its spilled rows take no row's tuple id"
);

done_testing();
