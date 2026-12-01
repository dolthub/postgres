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

# A newest manifest that isn't whole (bugs row 556): the start opens the
# previous generation with a WARNING and every process of that server reads
# it, the next write of the newest sets the damaged file aside, and a newest
# damaged under a running server whose start didn't open its previous
# generation is still refused.

use strict;
use warnings FATAL => 'all';
use PostgreSQL::Test::Cluster;
use PostgreSQL::Test::Utils;
use Test::More;

my $node = PostgreSQL::Test::Cluster->new('fallback');
$node->init;
$node->start;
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

# Returns a file's bytes.
sub bytes_of
{
	my ($path) = @_;
	open(my $in, '<:raw', $path) or die "could not read $path: $!";
	local $/;
	my $bytes = <$in>;
	close($in);
	return $bytes;
}

# Flips a file's first byte.
sub damaged
{
	my ($path) = @_;
	my $bytes = bytes_of($path);
	open(my $out, '>:raw', $path) or die "could not write $path: $!";
	print $out chr(ord(substr($bytes, 0, 1)) ^ 0xff) . substr($bytes, 1);
	close($out);
	return;
}

# A start that finds a newest manifest not whole warns and opens the previous
# generation, and the database reads every row, those redo replays after its
# checkpoint included; a fold before any checkpoint reads the repository's
# manifest through that generation; a crash before any checkpoint leaves the
# same for the next start.
my $torn = made('torn');
$node->safe_psql('torn', 'INSERT INTO logged SELECT generate_series(4, 6)');
$node->stop('immediate');
damaged("$versioned/$torn/manifest");
my $offset = -s $node->logfile;
$node->start;
like(
	slurp_file($node->logfile, $offset),
	qr/database $torn: its newest manifest is not whole, so both generations are kept for the fallback of redo/,
	'a start warns of a newest manifest not whole');
is( $node->safe_psql(
		'torn', 'SELECT count(*), count(DISTINCT n) FROM logged'),
	'6|6',
	'the database reads every row through the previous generation');
my ($code, $stdout, $stderr) =
  $node->psql('torn', "SELECT doltgres_test_fold('logged')");
is($stderr, '',
	"a fold before any checkpoint reads the manifest's previous generation");
$node->stop('immediate');
$node->start;
is( $node->safe_psql(
		'torn', 'SELECT count(*), count(DISTINCT n) FROM logged'),
	'6|6',
	'a crash before any checkpoint leaves the same for the next start');

# After the start's fallback a checkpoint with nothing to save for the
# database writes the previous generation as the newest, setting the damaged
# file aside, and both generations are whole and the same.
my $idle = made('idle');
$node->stop('immediate');
damaged("$versioned/$idle/manifest");
$node->start;
$node->safe_psql('postgres', 'CHECKPOINT');
ok(-f "$versioned/$idle/manifest.damaged",
	'a checkpoint sets the damaged newest manifest aside');
ok( bytes_of("$versioned/$idle/manifest") eq
	  bytes_of("$versioned/$idle/manifest.prev"),
	'and leaves both generations the same');
$node->stop('immediate');
$offset = -s $node->logfile;
$node->start;
unlike(
	slurp_file($node->logfile, $offset),
	qr/database $idle: its newest manifest is not whole/,
	'the next start finds the manifest whole');
is($node->safe_psql('idle', 'SELECT count(*) FROM logged'),
	'3', 'and the database reads its rows');

# A newest damaged under a running server whose start didn't open its previous
# generation is still refused: a fold can't read the manifest, and the
# checkpoint can't write it once more.
my $running = made('running');
$node->safe_psql('running', 'SELECT doltgres_test_session(true)');
$node->safe_psql('running',
	'INSERT INTO logged SELECT generate_series(4, 6)');
damaged("$versioned/$running/manifest");
($code, $stdout, $stderr) =
  $node->psql('running', "SELECT doltgres_test_fold('logged')");
like(
	$stderr,
	qr/ERROR:  pg_versioned\/$running\/manifest is not whole, which the startup process settles/,
	"a fold in a running server refuses a newest manifest its start didn't open the previous generation of"
);
$offset = -s $node->logfile;
$node->safe_psql('postgres', 'CHECKPOINT');
like(
	slurp_file($node->logfile, $offset),
	qr/could not write the manifest of database $running once more: .*manifest is not whole, which the startup process settles/,
	"a running server refuses a newest manifest its start didn't open the previous generation of"
);
ok(!-f "$versioned/$running/manifest.damaged", 'and sets nothing aside');

$node->stop('immediate');
done_testing();
