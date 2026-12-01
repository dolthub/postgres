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

# ALTER DATABASE SET TABLESPACE failing at each point of a move (bugs row
# 560): a repository that can't be read is refused before the commit, an
# error or a crash before the commit leaves no copy, a crash between the
# commit and the finish leaves the move for the database's next open, and a
# finish that meets a damaged copy leaves the database skipped, not the server
# down; each is followed by a start that comes up.

use strict;
use warnings FATAL => 'all';
use PostgreSQL::Test::Cluster;
use PostgreSQL::Test::Utils;
use Test::More;

if ($ENV{enable_injection_points} ne 'yes')
{
	plan skip_all => 'Injection points not supported by this build';
}

my $node = PostgreSQL::Test::Cluster->new('move_failed');
$node->init;
$node->start;
$node->safe_psql('postgres', 'CREATE EXTENSION injection_points');
my $versioned = $node->data_dir . '/pg_versioned';
my $location = PostgreSQL::Test::Utils::tempdir_short();
$node->safe_psql('postgres',
	"CREATE TABLESPACE elsewhere LOCATION '$location'");
my $elsewhere = $node->safe_psql('postgres',
	"SELECT oid FROM pg_tablespace WHERE spcname = 'elsewhere'");

# Makes a database with a table of three rows, checkpointed, and returns its
# OID.
sub made
{
	my ($name) = @_;
	$node->safe_psql('postgres', "CREATE DATABASE $name");
	$node->safe_psql($name,
		'CREATE TABLE logged (n int PRIMARY KEY); INSERT INTO logged SELECT generate_series(1, 3)'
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

# Returns the directories of a database's repository and its copy standing in
# the new tablespace.
sub moved_dirs
{
	my ($oid) = @_;
	my @dirs = sort grep { -d } glob("$location/*/pg_versioned/$oid*");
	return @dirs;
}

# Returns the tablespace a database's row names.
sub space_of
{
	my ($name) = @_;
	return $node->safe_psql('postgres',
		"SELECT dattablespace FROM pg_database WHERE datname = '$name'");
}

# Before the commit: a database whose manifest can't be read in either
# generation is refused, its row keeps its tablespace, nothing stands in the
# new one, and the server restarts.
my $unread = made('unread');
$node->stop;
my $unread_whole = damaged("$versioned/$unread/manifest");
my $unread_previous = damaged("$versioned/$unread/manifest.prev");
$node->start;
my ($code, $stdout, $stderr) =
  $node->psql('postgres', 'ALTER DATABASE unread SET TABLESPACE elsewhere');
like(
	$stderr,
	qr/ERROR:  .*pg_versioned\/$unread\/manifest and its previous generation are damaged/,
	'a move of a repository that cannot be read is refused');
isnt(space_of('unread'), $elsewhere, 'and its database keeps its tablespace');
is(scalar(moved_dirs($unread)),
	0, 'and nothing of it stands in the new tablespace');
$node->restart;
ok(1, 'the server restarts after the refused move');
$node->stop;
restored("$versioned/$unread/manifest", $unread_whole);
restored("$versioned/$unread/manifest.prev", $unread_previous);
$node->start;

# An error after the copy and before the commit: the abort removes the copy,
# the server restarts, and the move then succeeds.
my $erred = made('erred');
$node->safe_psql('postgres',
	"SELECT injection_points_attach('doltgres-store-move-copied', 'error')");
($code, $stdout, $stderr) =
  $node->psql('postgres', 'ALTER DATABASE erred SET TABLESPACE elsewhere');
$node->safe_psql('postgres',
	"SELECT injection_points_detach('doltgres-store-move-copied')");
like($stderr, qr/ERROR:/, 'an error after the copy fails the move');
is(scalar(moved_dirs($erred)), 0, "the abort removes the move's copy");
$node->restart;
$node->safe_psql('postgres', 'ALTER DATABASE erred SET TABLESPACE elsewhere');
is(space_of('erred'), $elsewhere, 'the move then succeeds');
is($node->safe_psql('erred', 'SELECT count(*) FROM logged'),
	'3', 'and the database reads its rows');

# A crash after the copy and before the commit: the start removes the copy,
# and the database stays in its old tablespace.
my $crashed = made('crashed');
$node->safe_psql('postgres',
	"SELECT injection_points_attach('doltgres-store-move-copied', 'wait')");
my $mover = $node->background_psql('postgres', on_error_stop => 0);
$mover->query_until(qr/start/,
	"\\echo start\nALTER DATABASE crashed SET TABLESPACE elsewhere;\n");
$node->wait_for_event('client backend', 'doltgres-store-move-copied');
is(scalar(moved_dirs($crashed)), 1, 'the copy stands before the commit');
$node->stop('immediate');
eval { $mover->quit; };
$node->start;
is(scalar(moved_dirs($crashed)),
	0, 'the start after a crash before the commit removes the copy');
isnt(space_of('crashed'), $elsewhere,
	'and the database keeps its tablespace');
is($node->safe_psql('crashed', 'SELECT count(*) FROM logged'),
	'3', 'and reads its rows');

# A crash between the commit and the finish: the start comes up, and the
# database's next open finishes the move.
my $between = made('between');
$node->safe_psql('postgres',
	"SELECT injection_points_attach('doltgres-store-move-finishing', 'wait')"
);
$mover = $node->background_psql('postgres', on_error_stop => 0);
$mover->query_until(qr/start/,
	"\\echo start\nALTER DATABASE between SET TABLESPACE elsewhere;\n");
$node->wait_for_event('client backend', 'doltgres-store-move-finishing');
$node->stop('immediate');
eval { $mover->quit; };
$node->start;
is(space_of('between'), $elsewhere,
	'a crash between the commit and the finish keeps the committed move');
is($node->safe_psql('between', 'SELECT count(*) FROM logged'),
	'3', "the database's next open finishes the move and reads its rows");
ok( -d (glob("$location/*/pg_versioned/$between"))[0]
	  && !-d "$versioned/$between",
	'and its repository stands in the new tablespace alone');

# A finish that meets a copy damaged in both generations: the start comes up
# with the database skipped and warned of, and once the copy is whole again
# the next start finishes the move and the database reads every row.
my $finish = made('finish');
$node->safe_psql('postgres',
	"SELECT injection_points_attach('doltgres-store-move-logged', 'wait')");
$mover = $node->background_psql('postgres', on_error_stop => 0);
$mover->query_until(qr/start/,
	"\\echo start\nALTER DATABASE finish SET TABLESPACE elsewhere;\n");
$node->wait_for_event('client backend', 'doltgres-store-move-logged');
my ($copy) = grep { /\.moving$/ } moved_dirs($finish);
my $copy_whole = damaged("$copy/manifest");
my $copy_previous = damaged("$copy/manifest.prev");
$node->stop('immediate');
eval { $mover->quit; };
my $offset = -s $node->logfile;
$node->start;
like(
	slurp_file($node->logfile, $offset),
	qr/WARNING:  .*$finish\/manifest and its previous generation are damaged/,
	'a start whose move finish meets a damaged copy warns and comes up');
($code, $stdout, $stderr) =
  $node->psql('finish', 'SELECT count(*) FROM logged');
like($stderr, qr/ERROR:/, 'and refuses the database');
$node->stop;
my ($finished) = (
	glob("$location/*/pg_versioned/$finish"),
	glob("$location/*/pg_versioned/$finish.moving"));
restored("$finished/manifest", $copy_whole);
restored("$finished/manifest.prev", $copy_previous);
$node->start;
is( $node->safe_psql('finish', 'SELECT count(*) FROM logged'),
	'3',
	'once the copy is whole again the next start finishes the move and the database reads every row'
);
ok(!-d "$versioned/$finish", 'and its old directory is gone');

$node->stop;
done_testing();
