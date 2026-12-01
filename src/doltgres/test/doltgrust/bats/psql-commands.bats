#!/usr/bin/env bats
#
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
#
# The fork's replacement, with bodies for the two tests Doltgrust skips as not yet implemented, each checking stock
# Postgres 19's output, for Doltgrust's bats/psql-commands.bats at 1cc06b328cd9.
load $BATS_TEST_DIRNAME/setup/common.bash

setup() {
    setup_common
    start_sql_server
    query_server <<SQL
    CREATE TABLE test1 (pk BIGINT PRIMARY KEY, v1 SMALLINT);
    CREATE TABLE test2 (pk BIGINT PRIMARY KEY, v1 INTEGER, v2 SMALLINT);
    INSERT INTO test1 VALUES (1, 2), (6, 7);
    INSERT INTO test2 VALUES (3, 4, 5), (8, 9, 0);
    CREATE VIEW testview AS SELECT * FROM test1;
SQL
}

teardown() {
    teardown_common
}

@test 'psql-commands: \l' {
    run query_server -c "\l"
    [ "$status" -eq 0 ]
    [[ "$output" =~ "postgres" ]] || false
}

@test 'psql-commands: \dt' {
    run query_server --csv -c "\dt"
    echo "$output"
    [ "$status" -eq 0 ]
    [[ "$output" =~ "public,test1,table,postgres" ]] || false
    [[ "$output" =~ "public,test2,table,postgres" ]] || false
}

@test 'psql-commands: \dt table' {
    run query_server --csv -c "\dt test2"
    echo "$output"
    [ "$status" -eq 0 ]
    [[ "$output" =~ "public,test2,table,postgres" ]] || false
    [ "${#lines[@]}" -eq 2 ]
}

@test 'psql-commands: \d' {
    run query_server --csv -c "\d"
    [ "$status" -eq 0 ]
    [[ "$output" =~ "public,test1,table,postgres" ]] || false
    [[ "$output" =~ "public,test2,table,postgres" ]] || false
    [[ "$output" =~ "public,testview,view,postgres" ]] || false
 }

@test 'psql-commands: \d table' {
    run query_server --csv -c "\d test2"
    [ "$status" -eq 0 ]
    [ "${lines[0]}" = "Column,Type,Collation,Nullable,Default" ]
    [ "${lines[1]}" = "pk,bigint,,not null," ]
    [ "${lines[2]}" = "v1,integer,,," ]
    [ "${lines[3]}" = "v2,smallint,,," ]
    [ "${#lines[@]}" -eq 4 ]
}

@test 'psql-commands: \dn' {
    run query_server --csv -c "\dn"
    [ "$status" -eq 0 ]
    [[ "$output" =~ "public,pg_database_owner" ]] || false
    [ "${#lines[@]}" -eq 2 ]
}

@test 'psql-commands: \df' {
    run query_server -c "\df"
    [ "$status" -eq 0 ]
    [[ "$output" =~ "0 rows" ]] || false
}

@test 'psql-commands: \dv' {
    run query_server --csv -c "\dv"
    [ "$status" -eq 0 ]
    [[ "$output" =~ "public,testview,view,postgres" ]] || false
    [ "${#lines[@]}" -eq 2 ]
}

@test 'psql-commands: \du' {
    run query_server --csv -c "\du"
    [ "$status" -eq 0 ]
    [ "${lines[0]}" = "Role name,Attributes" ]
    [ "${lines[1]}" = 'postgres,"Superuser, Create role, Create DB, Replication, Bypass RLS"' ]
    [ "${#lines[@]}" -eq 2 ]
}
