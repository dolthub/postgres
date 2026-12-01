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

# The repositories' behind records (bugs row 549): a checkpoint that can't
# write a manifest once more and a start that skips a database write one, a
# crash right after the write leaves it for the next start, the WAL is kept
# from its position, the start that loads the database replays from there,
# and a record goes once a manifest holds what it held back, or with its
# database.

use strict;
use warnings FATAL => 'all';
use PostgreSQL::Test::Cluster;
use PostgreSQL::Test::Utils;
use Test::More;

if ($ENV{enable_injection_points} ne 'yes')
{
	plan skip_all => 'Injection points not supported by this build';
}

my $node = PostgreSQL::Test::Cluster->new('behind');
$node->init;
$node->start;
$node->safe_psql('postgres', 'CREATE EXTENSION injection_points');
my $versioned = $node->data_dir . '/pg_versioned';

# Makes a database with a table of three rows, checkpointed, and returns its
# OID.
sub made
{
	my ($name) = @_;
	$node->safe_psql('postgres', "CREATE DATABASE $name");
	$node->safe_psql($name,
		'CREATE EXTENSION doltgres_test; CALL doltgres_test_twins(); CREATE TABLE logged (n int PRIMARY KEY); INSERT INTO logged SELECT generate_series(1, 3)'
	);
	$node->safe_psql('postgres', 'CHECKPOINT');
	return $node->safe_psql('postgres',
		"SELECT oid FROM pg_database WHERE datname = '$name'");
}

# Flips a file's first byte, returning its bytes as they were.
sub damaged
{
	my ($path) = @_;
	open(my $in, '<:raw', $path) or die "could not read $path: $!";
	local $/;
	my $bytes = <$in>;
	close($in);
	open(my $out, '>:raw', $path) or die "could not write $path: $!";
	print $out chr(ord(substr($bytes, 0, 1)) ^ 0xff) . substr($bytes, 1);
	close($out);
	return $bytes;
}

# Writes a file's bytes back.
sub restored
{
	my ($path, $bytes) = @_;
	open(my $out, '>:raw', $path) or die "could not write $path: $!";
	print $out $bytes;
	close($out);
	return;
}

# Damages both generations of a database's manifest, so a start skips the
# database rather than reading the previous one, returning their bytes.
sub skipped
{
	my ($oid) = @_;
	return [
		damaged("$versioned/$oid/manifest"),
		damaged("$versioned/$oid/manifest.prev")
	];
}

# Writes both generations of a database's manifest back.
sub unskipped
{
	my ($oid, $whole) = @_;
	restored("$versioned/$oid/manifest", $whole->[0]);
	restored("$versioned/$oid/manifest.prev", $whole->[1]);
	return;
}

# Returns the position a database's behind record holds, as an LSN's text.
sub position
{
	my ($oid) = @_;
	my $path = "$versioned/$oid/behind";
	open(my $in, '<:raw', $path) or die "could not read $path: $!";
	local $/;
	my ($low, $high) = unpack('VV', substr(<$in>, 0, 8));
	close($in);
	return sprintf('%X/%08X', $high, $low);
}

# Returns the name of the WAL segment that holds a position on timeline 1.
sub segment
{
	my ($lsn) = @_;
	my ($high, $low) = map { hex } split('/', $lsn);
	return sprintf('%08X%08X%08X', 1, $high, $low >> 24);
}

# Returns the redo point of the last checkpoint completed.
sub redo_point
{
	return $node->safe_psql('postgres',
		'SELECT redo_lsn FROM pg_control_checkpoint()');
}

# A checkpoint that can't write a manifest once more, its newest damaged after
# a save outside a checkpoint, warns and completes, writing the database's
# record at the redo point it keeps the WAL from; the WAL from there stays
# through later checkpoints; a start after the newest manifest is made whole
# again reads every row once, and a checkpoint after it removes the record.
my $even = made('even');
$node->safe_psql('even', 'INSERT INTO logged SELECT generate_series(4, 6)');
$node->safe_psql('postgres', 'CHECKPOINT');
my $kept = redo_point();
$node->safe_psql('even', 'SELECT doltgres_test_session(true)');
my $whole = damaged("$versioned/$even/manifest");
my $offset = -s $node->logfile;
$node->safe_psql('postgres', 'CHECKPOINT');
like(
	slurp_file($node->logfile, $offset),
	qr/could not write the manifest of database $even once more/,
	"a checkpoint warns of a manifest it can't write once more and completes"
);
is(position($even), $kept,
	"and writes its database's behind record at the redo point it keeps the WAL from"
);
$node->safe_psql('postgres',
	'SELECT pg_switch_wal(); CHECKPOINT; SELECT pg_switch_wal(); CHECKPOINT');
ok( -f $node->data_dir . '/pg_wal/' . segment($kept),
	"the WAL from the behind record's position stays through later checkpoints"
);
restored("$versioned/$even/manifest", $whole);
$node->stop('immediate');
$node->start;
is( $node->safe_psql(
		'even', 'SELECT count(*), count(DISTINCT n) FROM logged'),
	'6|6',
	'the start after the manifest is whole again reads every row once');
$node->safe_psql('postgres', 'CHECKPOINT');
ok(!-f "$versioned/$even/behind",
	'a checkpoint after that start removes the record');

# A crash right after a checkpoint writes a record leaves it with its
# position; the next start opens the previous manifest generation, and its
# replay from the record, finding none of the database's records, removes it.
my $crashed = made('crashed');
$kept = redo_point();
$node->safe_psql('crashed', 'SELECT doltgres_test_session(true)');
$whole = damaged("$versioned/$crashed/manifest");
$node->safe_psql('postgres',
	"SELECT injection_points_attach('doltgres-store-behind-written', 'wait')"
);
my $checkpoint = $node->background_psql('postgres', on_error_stop => 0);
$checkpoint->query_until(qr/start/, "\\echo start\nCHECKPOINT;\n");
$node->wait_for_event('checkpointer', 'doltgres-store-behind-written');
$node->stop('immediate');
eval { $checkpoint->quit; };
is(position($crashed), $kept,
	'a crash right after the write leaves the record and its position');
$node->start;
is($node->safe_psql('crashed', 'SELECT count(*) FROM logged'),
	'3', 'the database reads its rows');
ok( !-f "$versioned/$crashed/behind",
	"and the start's replay, finding none of its records, removes the record"
);

# A start that skips a database writes its record at the start's redo point;
# checkpoints that don't save the database keep it; the start after the
# manifest is whole again, finding none of the database's records past the
# position, removes it at once.
my $idle = made('idle');
$node->stop;
$whole = skipped($idle);
$node->start;
my $skipped = redo_point();
is(position($idle), $skipped,
	"a start that skips a database writes its record at the start's redo point"
);
$node->safe_psql('postgres', 'CHECKPOINT; CHECKPOINT');
ok(-f "$versioned/$idle/behind",
	"checkpoints that don't save the skipped database keep its record");
$node->stop;
unskipped($idle, $whole);
$node->start;
ok( !-f "$versioned/$idle/behind",
	"a start whose replay finds none of the database's records removes the record"
);
is($node->safe_psql('idle', 'SELECT count(*) FROM logged'),
	'3', 'the database reads its rows');

# A record that isn't whole is warned of at the start.
my $torn = made('torn');
$node->stop;
$whole = skipped($torn);
$node->start;
$node->stop;
damaged("$versioned/$torn/behind");
$offset = -s $node->logfile;
$node->start;
like(
	slurp_file($node->logfile, $offset),
	qr/database $torn: its behind record isn't read: .*behind is not whole/,
	"a start warns of a behind record that isn't whole");

# DROP DATABASE removes a skipped database's record with its directory, and
# the next checkpoints release the WAL it held.
$node->safe_psql('postgres', 'DROP DATABASE torn');
ok(!-d "$versioned/$torn",
	"DROP DATABASE removes the database's directory and its record");
$node->safe_psql('postgres',
	'SELECT pg_switch_wal(); CHECKPOINT; SELECT pg_switch_wal(); CHECKPOINT');
is( $node->safe_psql(
		'postgres',
		"SELECT min(name) = (SELECT redo_wal_file FROM pg_control_checkpoint()) FROM pg_ls_waldir() WHERE name ~ '^[0-9A-F]{24}\$'"
	),
	't',
	'with no record left the checkpoints recycle the WAL');

# Two databases skipped by two starts hold the WAL from the older record's
# position; once the older one's manifest is whole again its start removes
# its record, and the checkpoints recycle the WAL up to the newer one's.
my $older = made('older');
$node->stop;
my $older_whole = skipped($older);
$node->start;
my $older_from = position($older);
my $newer = made('newer');
$node->safe_psql('postgres',
	'SELECT pg_switch_wal(); CHECKPOINT; SELECT pg_switch_wal(); CHECKPOINT');
$node->stop;
my $newer_whole = skipped($newer);
$node->start;
my $newer_from = position($newer);
$node->safe_psql('postgres',
	'SELECT pg_switch_wal(); CHECKPOINT; SELECT pg_switch_wal(); CHECKPOINT');
is( $node->safe_psql(
		'postgres',
		"SELECT min(name) FROM pg_ls_waldir() WHERE name ~ '^[0-9A-F]{24}\$'"
	),
	segment($older_from),
	"two databases' records hold the WAL from the older record's position");
$node->stop;
unskipped($older, $older_whole);
$node->start;
ok(!-f "$versioned/$older/behind",
	"the older database's start removes its record");
$node->safe_psql('postgres',
	'SELECT pg_switch_wal(); CHECKPOINT; SELECT pg_switch_wal(); CHECKPOINT');
is( $node->safe_psql(
		'postgres',
		"SELECT min(name) FROM pg_ls_waldir() WHERE name ~ '^[0-9A-F]{24}\$'"
	),
	segment($newer_from),
	"the checkpoints then hold the WAL from the newer record's position");
$node->stop;
unskipped($newer, $newer_whole);
$node->start;
ok(!-f "$versioned/$newer/behind",
	"the newer database's start removes its record");

$node->stop;
done_testing();
