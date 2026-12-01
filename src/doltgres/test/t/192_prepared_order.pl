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

# A prepared transaction's row spills at its PREPARE TRANSACTION, and a read
# places the spilled row in its key's chain in commit order. An aborted
# insert of an identical row tops the chain until a fold, and the read passes
# over it, so the row a later DELETE removed stays removed (bugs row 599). No
# fold runs, so the versions stay in the delta.

use strict;
use warnings FATAL => 'all';
use PostgreSQL::Test::Cluster;
use PostgreSQL::Test::Utils;
use Test::More;

my $node = PostgreSQL::Test::Cluster->new('prepared_order');
$node->init;
$node->append_conf('postgresql.conf',
	"max_prepared_transactions = 2\nfold_threshold = 1GB\nfold_timeout = 3600s\nautovacuum = off"
);
$node->start;
is( $node->safe_psql(
		'postgres', q{
CREATE TABLE t (id int);
BEGIN;
INSERT INTO t VALUES (1);
PREPARE TRANSACTION 'x';
COMMIT PREPARED 'x';
DELETE FROM t;
BEGIN;
INSERT INTO t VALUES (1);
ROLLBACK;
SELECT count(*) FROM t;
}),
	'0',
	'a row a COMMIT PREPARED wrote and a DELETE removed stays removed under an aborted insert of the same row'
);

$node->stop;
done_testing();
