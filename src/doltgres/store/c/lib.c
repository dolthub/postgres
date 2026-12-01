/*
 * Copyright 2026 Dolthub, Inc.
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *     http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

/*
 * The server's storage across its repositories: what each checkpoint does for
 * every repository's packs at once. A checkpoint writes each idle
 * repository's newest manifest once more where its two generations may
 * differ, and keeps the WAL from the redo point of the checkpoint before it
 * while any repository's generations may still differ, reading that WAL
 * through once and warning of a segment it can't read.
 */
#ifndef FRONTEND
#include "postgres.h"
#else
#include "postgres_fe.h"
#endif

#include "doltgres/chunks/file.h"
#include "doltgres/chunks/packs.h"
#include "doltgres/chunks/packs/backend.h"
#include "doltgres/chunks/packs/dropped.h"
#include "doltgres/chunks/packs/generation.h"
#include "doltgres/chunks/packs/open.h"
#include "doltgres/chunks/packs/shared.h"
#include "doltgres/host/lib.h"
#include "doltgres/host/shared.h"
#include "doltgres/repo/lib.h"
#include "doltgres/std/num.h"
#include "doltgres/std/path.h"
#include "doltgres/std/unwind.h"
#include "doltgres/std/vec.h"
#include "doltgres/store/databases.h"
#include "doltgres/store/lib.h"
#include "doltgres/trees/published.h"
#include "doltgres/txn/runs.h"
#include "doltgres/txn/state.h"

#ifdef DOLTGRES_TEST_STORE
#include "doltgres/chunks/file.h"
#include "doltgres/chunks/packs.h"
#include "doltgres/chunks/packs/backend.h"
#include "doltgres/chunks/packs/open.h"
#include "doltgres/simc/simc.h"
#include "doltgres/std/io.h"
#include "doltgres/std/path.h"
#include "doltgres/std/slice.h"
#include "doltgres/std/str.h"
#include "doltgres/std/test.h"
#include "doltgres/std/test_fs.h"
#include "doltgres/store/fixtures.h"
#endif

#define RUST_FILE "store" STD_SEP "src" STD_SEP "lib.rs"

/*
 * STORE_STORE_STATE_SINGLE_OPS is StoreState's Shape and Single: store's
 * single record, of three atomics, the kept redo point, a capture's, and the
 * oldest behind record's position.
 */
const HostSharedSingleOps STORE_STORE_STATE_SINGLE_OPS = {
	.shape = {.id = UINT64CONST(0x73746f7265000001), .atomics = 3},
	.words = host_shared_Single_words,
};

static bool store_dropped_generations(HostIoIo *io, HostError *error);

/*
 * store_checkpoint is the fork's work at each checkpoint and restartpoint,
 * at its redo point: it writes each marked repository's newest manifest once
 * more, then stores the redo point of the last checkpoint completed as the
 * point the WAL is kept from, passes over the behind records while one is
 * held or a manifest wasn't evened (bugs row 549), and while a manifest is
 * still marked it reads the WAL kept, from there to this checkpoint's redo
 * point, warning of any it can't read. With no base backup counted in, it first removes the
 * generations backups kept (bugs row 178), as a collection that a backup's
 * start waits for. A bootstrap process only leaves the marker that tells the
 * start after it to make template1's repository.
 */
bool
store_checkpoint(HostIoIo *io, HostLsn redo, HostError *error)
{
	HostSharedRecord record;
	HostSharedOp load = {.tag = HOST_SHARED_OP_LOAD};
	HostSharedOp exchange = {.tag = HOST_SHARED_OP_EXCHANGE};
	ChunksErrorError failed;
	HostLsn		kept;
	HostLsn		behind;
	bool		marked;
	StdVec		uneven;
	bool		ok;

	if (!host_shared_ready())
		return store_databases_bootstrapped(io, error);
	if (!store_dropped_generations(io, error))
		return false;
	std_vec_new(&uneven, sizeof(uint64), _Alignof(uint64));
	ok = chunks_packs_shared_even_manifests(io, &uneven, &failed);
	if (!ok)
		*error = chunks_packs_shared_raised(&failed);
	ok = ok && host_pause(HOST_SHARED_IO_PAUSES(io), "doltgres-store-evened", error) &&
		host_last_redo(HOST_IO_IO_IO_DOORS(io), &kept, error) &&
		host_shared_single(&STORE_STORE_STATE_SINGLE_OPS, &record, error);
	if (ok)
	{
		exchange.u.exchange.f0 = host_shared_Record_atomic(record, STORE_KEPT_REDO_INDEX, load);
		exchange.u.exchange.f1 = kept;
		(void) host_shared_Record_atomic(record, STORE_KEPT_REDO_INDEX, exchange);
		ok = kept == 0 ||
			(store_behind_hold(&behind, error) &&
			 ((uneven.len == 0 && behind == 0) || store_behind_checkpointed(io, kept, &uneven, error)));
	}
	std_vec_free_Checked(&uneven, sizeof(uint64), _Alignof(uint64));
	if (!ok || kept == 0)
		return ok;
	if (!chunks_packs_shared_marked(io, &marked, &failed))
	{
		*error = chunks_packs_shared_raised(&failed);
		return false;
	}
	return !marked || store_read_kept_wal(io, kept, redo, error);
}

/* store_dropped_generations_frame_0_t is dropped_generations' state across its pad: the repositories, and whether its collection began. */
typedef struct store_dropped_generations_frame_0_t
{
	HostIoIo   *io;
	HostError  *error;
	bool		ok;
	StdVec		repositories;
	bool		began;
} store_dropped_generations_frame_0_t;

/*
 * store_dropped_generations_pad_0 is dropped_generations' pad: the
 * repositories, and the collection once begun, an unwind's too, so that no
 * base backup waits on it forever (bugs row 502).
 */
static void
store_dropped_generations_pad_0(void *frame_)
{
	store_dropped_generations_frame_0_t *frame = frame_;

	std_vec_free_Checked(&frame->repositories, sizeof(std_TupleU32U32_t), _Alignof(std_TupleU32U32_t));
	std_vec_new(&frame->repositories, sizeof(std_TupleU32U32_t), _Alignof(std_TupleU32U32_t));
	if (frame->began)
	{
		frame->began = false;
		host_collection_end();
	}
}

/* store_dropped_generations_body_0 is dropped_generations' body. */
static void
store_dropped_generations_body_0(void *frame_)
{
	store_dropped_generations_frame_0_t *frame = frame_;
	ChunksErrorError failed;

	if (!host_collection_begin())
	{
		frame->ok = true;
		goto done;
	}
	frame->began = true;
	frame->ok = false;
	if (!chunks_packs_open_repositories(HOST_IO_IO_READ_DOORS(frame->io), &frame->repositories, &failed))
	{
		*frame->error = chunks_packs_shared_raised(&failed);
		goto done;
	}
	for (size_t k = 0, k_len = frame->repositories.len; k < k_len; k++)
	{
		const std_TupleU32U32_t *found = &STD_VEC_AT(&frame->repositories, std_TupleU32U32_t, k);

		if (!chunks_packs_generation_Packs_drop_generations(HOST_IO_IO_IO_DOORS(frame->io), found->f0, found->f1,
															&failed))
		{
			*frame->error = chunks_packs_shared_raised(&failed);
			goto done;
		}
	}
	frame->ok = true;
done:
	store_dropped_generations_pad_0(frame);
}

/*
 * store_dropped_generations removes the generations base backups kept in
 * every repository's directories, as a collection that a backup's start
 * waits for, and removes none while a base backup is counted in.
 */
static bool
store_dropped_generations(HostIoIo *io, HostError *error)
{
	store_dropped_generations_frame_0_t frame = {.io = io, .error = error};

	std_vec_new(&frame.repositories, sizeof(std_TupleU32U32_t), _Alignof(std_TupleU32U32_t));
	std_landing(&frame, store_dropped_generations_body_0, store_dropped_generations_pad_0);
	return frame.ok;
}

/* store_kept_frame_0_t is kept's state across its pad: the repositories, the packs, and the reader. */
typedef struct store_kept_frame_0_t
{
	HostIoIo   *io;
	HostLsn		checkpoint;
	HostError  *error;
	bool		ok;
	StdVec		repositories;
	ChunksPacksBackendPacks packs;
	bool		packs_live;
	HostSharedReader reading;
	bool		reading_live;
} store_kept_frame_0_t;

/* store_kept_pad_0 is kept's pad: the reader, the packs, then the repositories. */
static void
store_kept_pad_0(void *frame_)
{
	store_kept_frame_0_t *frame = frame_;

	if (frame->reading_live)
	{
		frame->reading_live = false;
		host_shared_Reader_drop(&frame->reading);
	}
	if (frame->packs_live)
	{
		frame->packs_live = false;
		chunks_packs_backend_Packs_drop(&frame->packs);
	}
	std_vec_free_Checked(&frame->repositories, sizeof(std_TupleU32U32_t), _Alignof(std_TupleU32U32_t));
	std_vec_new(&frame->repositories, sizeof(std_TupleU32U32_t), _Alignof(std_TupleU32U32_t));
}

/* store_kept_body_0 is kept's body: each repository's packs opened, kept, and closed, a failure warned of before the close. */
static void
store_kept_body_0(void *frame_)
{
	store_kept_frame_0_t *frame = frame_;
	ChunksErrorError failed;
	HostError	failure;
	uint8		code[5];

	frame->ok = false;
	if (!chunks_packs_open_repositories(HOST_IO_IO_READ_DOORS(frame->io), &frame->repositories, &failed))
	{
		*frame->error = chunks_packs_shared_raised(&failed);
		goto done;
	}
	for (size_t k = 0, k_len = frame->repositories.len; k < k_len; k++)
	{
		const std_TupleU32U32_t *found = &STD_VEC_AT(&frame->repositories, std_TupleU32U32_t, k);
		bool		dropping;
		bool		closed;

		if (!chunks_packs_open_dropping(HOST_IO_IO_READ_DOORS(frame->io), found->f0, found->f1, &dropping, &failed))
		{
			*frame->error = chunks_packs_shared_raised(&failed);
			goto done;
		}
		if (dropping)
			continue;
		if (!chunks_packs_open_Packs_open(frame->io, found->f0, found->f1, &frame->packs, &failed))
		{
			*frame->error = chunks_packs_shared_raised(&failed);
			goto done;
		}
		frame->packs_live = true;
		if (!host_shared_read(frame->io, &frame->reading, frame->error))
			goto done;
		frame->reading_live = true;
		if (!chunks_packs_generation_Packs_keep(&frame->packs, frame->io, frame->checkpoint, &failed))
		{
			failure = chunks_packs_shared_raised(&failed);
			if (!store_databases_warned(frame->io, &failure, "the base backup's start", code, frame->error))
				goto done;
			frame->packs_live = false;
			if (!chunks_packs_backend_Packs_close(&frame->packs, frame->io, &frame->reading, &failed))
			{
				*frame->error = chunks_packs_shared_raised(&failed);
				goto done;
			}
			*frame->error = store_databases_failed(code, "could not keep the backup's generation of database ",
												   found->f0);
			goto done;
		}
		frame->packs_live = false;
		closed = chunks_packs_backend_Packs_close(&frame->packs, frame->io, &frame->reading, &failed);
		frame->reading_live = false;
		host_shared_Reader_drop(&frame->reading);
		if (!closed)
		{
			*frame->error = chunks_packs_shared_raised(&failed);
			goto done;
		}
	}
	frame->ok = true;
done:
	store_kept_pad_0(frame);
}

/*
 * store_kept keeps each repository's generation of its list files and
 * manifest under the name of a base backup's checkpoint, in
 * do_pg_backup_start after the checkpoint, for a server restored from the
 * backup to settle from (§III.9, bugs row 178); a dropped repository keeps
 * none. A repository whose generation it can't keep is reported at WARNING
 * before its hold is closed, and fails the backup's start.
 */
bool
store_kept(HostIoIo *io, HostLsn checkpoint, HostError *error)
{
	store_kept_frame_0_t frame = {.io = io, .checkpoint = checkpoint, .error = error};

	std_vec_new(&frame.repositories, sizeof(std_TupleU32U32_t), _Alignof(std_TupleU32U32_t));
	std_landing(&frame, store_kept_body_0, store_kept_pad_0);
	return frame.ok;
}

/*
 * store_stand returns the timeline, and the position up to which the WAL can
 * be read, that a read of the kept WAL ending at a position stands on: once
 * recovery has ended, the insertion timeline up to the flushed position;
 * while WAL is replayed, replay's timeline up to its position, or the
 * insertion timeline once recovery's end has set it; and before replay
 * begins, recovery's target timeline up to the position itself.
 */
static void
store_stand(const HostWalStand *stood, HostLsn to, uint32 *timeline, HostLsn *upto)
{
	if (!stood->recovering)
	{
		*timeline = stood->insertion_timeline;
		*upto = stood->flushed;
	}
	else if (stood->insertion_timeline == 0 && stood->replayed_timeline == 0)
	{
		*timeline = stood->target_timeline;
		*upto = to;
	}
	else if (stood->insertion_timeline == 0)
	{
		*timeline = stood->replayed_timeline;
		*upto = stood->replayed;
	}
	else
	{
		*timeline = stood->insertion_timeline;
		*upto = stood->replayed;
	}
}

/* store_kept_bound returns the timeline, and the position up to which the WAL can be read, of a read of the kept WAL ending at a position, on the stand the server's WAL is at. */
void
store_kept_bound(HostIoIo *io, HostLsn to, uint32 *timeline, HostLsn *upto)
{
	HostWalStand stood = host_wal_stand(HOST_IO_IO_IO_DOORS(io));

	store_stand(&stood, to, timeline, upto);
}

/* store_read_kept_wal reads the WAL kept for a manifest's fallback, from one position to another, on the stand the server's WAL is at, warning where it can't be read. */
bool
store_read_kept_wal(HostIoIo *io, HostLsn from, HostLsn to, HostError *error)
{
	uint32		timeline;
	HostLsn		upto;

	store_kept_bound(io, to, &timeline, &upto);
	return host_warn_kept_wal(HOST_IO_IO_IO_DOORS(io), from, to, timeline, upto, error);
}

/*
 * store_kept_segment returns the oldest WAL segment to keep, given the
 * oldest Postgres keeps: the segment of the stored redo point when a
 * repository's manifest generations may differ as the WAL is counted, and
 * otherwise the one given, as in a bootstrap process. While a collection's
 * capture reads the WAL it also keeps the segment of the capture's redo
 * point, as Doltgrust's collection holds the WAL (bugs row 406), and while a
 * behind record holds the WAL, the segment of the oldest one's position (bugs
 * row 549).
 */
bool
store_kept_segment(HostIoIo *io, uint64 segment, uint64 segment_size, uint64 *result, HostError *error)
{
	HostSharedRecord record;
	HostSharedOp load = {.tag = HOST_SHARED_OP_LOAD};
	ChunksErrorError failed;
	HostLsn		kept;
	HostLsn		captured;
	HostLsn		behind;
	bool		marked;

	*result = segment;
	if (!host_shared_ready())
		return true;
	if (!host_shared_single(&STORE_STORE_STATE_SINGLE_OPS, &record, error))
		return false;
	captured = host_shared_Record_atomic(record, STORE_CAPTURE_REDO_INDEX, load);
	if (captured != 0)
		*result = Min(segment, STD_DIV(u64, captured, segment_size, 128, 20));
	behind = host_shared_Record_atomic(record, STORE_BEHIND_INDEX, load);
	if (behind != 0)
		*result = Min(*result, STD_DIV(u64, behind, segment_size, 128, 20));
	kept = host_shared_Record_atomic(record, STORE_KEPT_REDO_INDEX, load);
	if (kept == 0)
		return true;
	if (!chunks_packs_shared_marked(io, &marked, &failed))
	{
		*error = chunks_packs_shared_raised(&failed);
		return false;
	}
	if (marked)
		*result = Min(*result, STD_DIV(u64, kept, segment_size, 128, 20));
	return true;
}

/*
 * store_behind_frame_0_t is the passes' state across their pad: their
 * arguments, the repositories, and a manifest's path and generations, each
 * while live.
 */
typedef struct store_behind_frame_0_t
{
	HostIoIo   *io;
	HostLsn		position;
	uint32		database;
	StdVec	   *replays;
	const StdVec *uneven;
	bool	   *has_result;
	HostLsn    *result;
	HostError  *error;
	bool		ok;

	/*
	 * repositories is a Vec<(u32, u32)>: each repository and its own
	 * tablespace.
	 */
	StdVec		repositories;
	bool		repositories_live;
	StdPathBuf	path;
	bool		path_live;
	StdVec		newest;
	bool		newest_live;
	StdVec		previous;
	bool		previous_live;
} store_behind_frame_0_t;

/* store_behind_read_dropped frees a manifest's path and generations the frame holds. */
static void
store_behind_read_dropped(store_behind_frame_0_t *frame)
{
	if (frame->previous_live)
		std_vec_free_Checked(&frame->previous, 1, 1);
	if (frame->newest_live)
		std_vec_free_Checked(&frame->newest, 1, 1);
	if (frame->path_live)
		std_vec_free_Checked(&frame->path.bytes, 1, 1);
	frame->previous_live = frame->newest_live = frame->path_live = false;
}

/* store_behind_pad_0 is the passes' pad: what the frame holds. */
static void
store_behind_pad_0(void *frame_)
{
	store_behind_frame_0_t *frame = frame_;

	store_behind_read_dropped(frame);
	if (frame->repositories_live)
		std_vec_free_Checked(&frame->repositories, sizeof(std_TupleU32U32_t), _Alignof(std_TupleU32U32_t));
	frame->repositories_live = false;
}

/* store_behind_listed lists the repositories into the frame. */
static bool
store_behind_listed(store_behind_frame_0_t *frame)
{
	ChunksErrorError failed;

	if (!chunks_packs_open_repositories(HOST_IO_IO_READ_DOORS(frame->io), &frame->repositories, &failed))
	{
		*frame->error = chunks_packs_shared_raised(&failed);
		return false;
	}
	frame->repositories_live = true;
	return true;
}

/*
 * store_behind_read reads a repository's record; one that isn't whole is
 * warned of, its database marked when starting, as a corrupt repository is,
 * and reads as a record of position 0, whose position isn't known.
 */
static bool
store_behind_read(store_behind_frame_0_t *frame, uint32 repository, uint32 own, bool starting, bool *has,
				  HostLsn *position)
{
	ChunksErrorError failed;
	HostError	raised;
	char		context[96];

	if (chunks_packs_dropped_behind(HOST_IO_IO_READ_DOORS(frame->io), repository, own, has, position, &failed))
		return true;
	raised = chunks_packs_shared_raised(&failed);
	if (memcmp(host_Error_sqlstate(&raised), "XX001", 5) != 0)
	{
		*frame->error = raised;
		return false;
	}
	*has = true;
	*position = 0;
	snprintf(context, sizeof(context), "database %u: its behind record isn't read", repository);
	return host_warn(HOST_IO_IO_IO_DOORS(frame->io), &raised, context, frame->error) &&
		(!starting ||
		 (txn_runs_dropped(frame->io, repository, frame->error) &&
		  txn_state_skipped(frame->io, repository, frame->error)));
}

/* store_behind_marked writes a repository's record at the frame's position, then pauses at doltgres-store-behind-written. */
static bool
store_behind_marked(store_behind_frame_0_t *frame, uint32 repository, uint32 own)
{
	ChunksErrorError failed;

	if (chunks_packs_dropped_behind_mark(HOST_IO_IO_IO_DOORS(frame->io), repository, own, frame->position, &failed))
		return host_pause(HOST_SHARED_IO_PAUSES(frame->io), "doltgres-store-behind-written", frame->error);
	*frame->error = chunks_packs_shared_raised(&failed);
	return false;
}

/* store_behind_held stores the oldest record's position as the point the WAL is held from, zero for none. */
static bool
store_behind_held(HostLsn oldest, HostError *error)
{
	HostSharedRecord record;
	HostSharedOp load = {.tag = HOST_SHARED_OP_LOAD};
	HostSharedOp exchange = {.tag = HOST_SHARED_OP_EXCHANGE};

	if (!host_shared_single(&STORE_STORE_STATE_SINGLE_OPS, &record, error))
		return false;
	exchange.u.exchange.f0 = host_shared_Record_atomic(record, STORE_BEHIND_INDEX, load);
	exchange.u.exchange.f1 = oldest;
	(void) host_shared_Record_atomic(record, STORE_BEHIND_INDEX, exchange);
	return true;
}

/* store_behind_started_body_0 is started's body. */
static void
store_behind_started_body_0(void *frame_)
{
	store_behind_frame_0_t *frame = frame_;
	HostLsn		oldest = 0;

	if (!host_shared_ready())
	{
		frame->ok = true;
		goto done;
	}
	if (!store_behind_listed(frame))
		goto done;
	for (size_t k = 0, k_len = frame->repositories.len; k < k_len; k++)
	{
		std_TupleU32U32_t found = STD_VEC_AT(&frame->repositories, std_TupleU32U32_t, k);
		bool		has;
		bool		marked;
		HostLsn		position;

		if (!store_behind_read(frame, found.f0, found.f1, true, &has, &position) ||
			!txn_state_marked(frame->io, found.f0, &marked, frame->error))
			goto done;
		if (marked && !has)
		{
			if (!store_behind_marked(frame, found.f0, found.f1))
				goto done;
			has = true;
			position = frame->position;
		}
		else if (!marked && has && position != 0)
		{
			std_TupleU32U64_t replay = {found.f0, position};

			std_vec_push_Checked(frame->replays, &replay, sizeof(replay), _Alignof(std_TupleU32U64_t));
		}
		if (has && position != 0 && (oldest == 0 || position < oldest))
			oldest = position;
	}
	frame->ok = store_behind_held(oldest, frame->error);
done:
	store_behind_pad_0(frame);
}

/*
 * store_behind_started is the start's pass over the records, after its load
 * of the checkpoint runs and before redo: a database the start skipped gets
 * a record at the start's redo point unless it has one, a loaded database
 * with a record is added to the replays with the record's position, and the
 * WAL is held from the oldest record's position. A record's write that fails
 * fails the start. A bootstrap process does nothing.
 */
bool
store_behind_started(HostIoIo *io, HostLsn redo, StdVec *replays, HostError *error)
{
	store_behind_frame_0_t frame = {.io = io, .position = redo, .replays = replays, .error = error};

	std_landing(&frame, store_behind_started_body_0, store_behind_pad_0);
	return frame.ok;
}

/* store_behind_own_body_0 finds the frame's database's repository and reads its record into the frame's results, or removes it when the frame has no results. */
static void
store_behind_own_body_0(void *frame_)
{
	store_behind_frame_0_t *frame = frame_;
	ChunksErrorError failed;

	if (!store_behind_listed(frame))
		goto done;
	frame->ok = true;
	if (frame->has_result != NULL)
		*frame->has_result = false;
	for (size_t k = 0, k_len = frame->repositories.len; k < k_len; k++)
	{
		std_TupleU32U32_t found = STD_VEC_AT(&frame->repositories, std_TupleU32U32_t, k);

		if (found.f0 != frame->database)
			continue;
		frame->ok = frame->has_result != NULL ?
			chunks_packs_dropped_behind(HOST_IO_IO_READ_DOORS(frame->io), found.f0, found.f1, frame->has_result,
										frame->result, &failed) :
			chunks_packs_dropped_caught_up(HOST_IO_IO_IO_DOORS(frame->io), found.f0, found.f1, &failed);
		if (!frame->ok)
			*frame->error = chunks_packs_shared_raised(&failed);
		break;
	}
done:
	store_behind_pad_0(frame);
}

/* store_behind_of reads a database's record: whether it has one, and its position. */
bool
store_behind_of(HostIoIo *io, uint32 database, bool *has_result, HostLsn *result, HostError *error)
{
	store_behind_frame_0_t frame = {.io = io, .database = database, .has_result = has_result, .result = result,
	.error = error};

	std_landing(&frame, store_behind_own_body_0, store_behind_pad_0);
	return frame.ok;
}

/*
 * store_behind_replayed removes a database's record once the start's replay
 * from its position found none of the database's records, so no change of it
 * lies past the position.
 */
bool
store_behind_replayed(HostIoIo *io, uint32 database, HostError *error)
{
	store_behind_frame_0_t frame = {.io = io, .database = database, .error = error};

	std_landing(&frame, store_behind_own_body_0, store_behind_pad_0);
	return frame.ok;
}

/* store_behind_uneven reports whether a checkpoint's evening couldn't write a repository's manifest once more. */
static bool
store_behind_uneven(const store_behind_frame_0_t *frame, uint32 repository)
{
	for (size_t k = 0, k_len = frame->uneven->len; k < k_len; k++)
		if (STD_VEC_AT(frame->uneven, uint64, k) == repository)
			return true;
	return false;
}

/*
 * store_behind_covered reports whether a repository's manifest holds what its
 * record held back: its two generations whole and the same, and the newest's
 * runs at or past the record's position.
 */
static bool
store_behind_covered(store_behind_frame_0_t *frame, uint32 repository, uint32 own, HostLsn position, bool *result)
{
	StdPathBuf	dir = host_tablespace_dir(repository, own);
	ChunksErrorError failed;
	ChunksFileFallback fallback;
	bool		has;
	bool		has_fallback;
	bool		has_previous;
	RepoManifest manifest;
	ChunksErrorWhere where;

	*result = false;
	std_path_join(dir.bytes.ptr, dir.bytes.len, CHUNKS_PACKS_MANIFEST, strlen(CHUNKS_PACKS_MANIFEST), &frame->path);
	std_vec_free_Checked(&dir.bytes, 1, 1);
	frame->path_live = true;
	if (!chunks_file_read_kept(HOST_IO_IO_READ_DOORS(frame->io), frame->path.bytes.ptr, frame->path.bytes.len, &has,
							   &frame->newest, &has_fallback, &fallback, &failed))
		goto raised;
	frame->newest_live = has;
	if (!has || has_fallback)
		return true;
	if (!chunks_file_read_previous(HOST_IO_IO_READ_DOORS(frame->io), frame->path.bytes.ptr, frame->path.bytes.len,
								   &has_previous, &frame->previous, &failed))
		goto raised;
	frame->previous_live = has_previous;
	if (!has_previous || frame->previous.len != frame->newest.len ||
		memcmp(frame->previous.ptr, frame->newest.ptr, frame->newest.len) != 0)
		return true;
	where = chunks_error_Where_file(frame->path.bytes.ptr, frame->path.bytes.len, frame->newest.ptr, 0);
	if (!repo_Manifest_decode(&where, frame->newest.ptr, frame->newest.len, trees_published_RepoId_unique(), &manifest,
							  &failed))
		goto raised;
	*result = manifest.has_runs && manifest.runs.redo >= position;
	repo_Manifest_drop(&manifest);
	return true;
raised:
	*frame->error = chunks_packs_shared_raised(&failed);
	return false;
}

/* store_behind_checkpointed_body_0 is checkpointed's body. */
static void
store_behind_checkpointed_body_0(void *frame_)
{
	store_behind_frame_0_t *frame = frame_;
	HostLsn		oldest = 0;
	HostLsn		held;

	if (!store_behind_hold(&held, frame->error) || !store_behind_listed(frame))
		goto done;
	for (size_t k = 0, k_len = frame->repositories.len; k < k_len; k++)
	{
		std_TupleU32U32_t found = STD_VEC_AT(&frame->repositories, std_TupleU32U32_t, k);
		bool		uneven = store_behind_uneven(frame, found.f0);
		bool		has;
		bool		marked;
		bool		covered;
		HostLsn		position;

		if (!store_behind_read(frame, found.f0, found.f1, false, &has, &position))
			goto done;
		if (has && position == 0)
		{
			if (held != 0 && (oldest == 0 || held < oldest))
				oldest = held;
			continue;
		}
		if (uneven && !has)
		{
			if (!store_behind_marked(frame, found.f0, found.f1))
				goto done;
			has = true;
			position = frame->position;
		}
		else if (!uneven && has)
		{
			ChunksErrorError failed;

			if (!txn_state_marked(frame->io, found.f0, &marked, frame->error))
				goto done;
			covered = false;
			if (!marked && !store_behind_covered(frame, found.f0, found.f1, position, &covered))
				goto done;
			store_behind_read_dropped(frame);
			if (covered)
			{
				if (!chunks_packs_dropped_caught_up(HOST_IO_IO_IO_DOORS(frame->io), found.f0, found.f1, &failed))
				{
					*frame->error = chunks_packs_shared_raised(&failed);
					goto done;
				}
				has = false;
			}
		}
		if (has && (oldest == 0 || position < oldest))
			oldest = position;
	}
	frame->ok = store_behind_held(oldest, frame->error);
done:
	store_behind_pad_0(frame);
}

/*
 * store_behind_checkpointed is a checkpoint's or restartpoint's pass over the
 * records, after its saves and its manifests' evening and before its record:
 * a repository whose manifest the evening couldn't write once more gets a
 * record at the kept redo point unless it has one, a loaded repository's
 * record is removed once its manifest holds what the record held back, and
 * the WAL is held from the oldest record's position. A record's write that
 * fails fails the checkpoint.
 */
bool
store_behind_checkpointed(HostIoIo *io, HostLsn kept, const StdVec *uneven, HostError *error)
{
	store_behind_frame_0_t frame = {.io = io, .position = kept, .uneven = uneven, .error = error};

	std_landing(&frame, store_behind_checkpointed_body_0, store_behind_pad_0);
	return frame.ok;
}

/*
 * store_behind_skipped marks a database redo passes over and writes its
 * behind record at a position in its repository's own directory, as a
 * start's skip does, unless it has one, and lowers the hold to it; the
 * record is durable before redo moves on (bugs row 560).
 */
bool
store_behind_skipped(HostIoIo *io, uint32 database, uint32 own, HostLsn position, HostError *error)
{
	ChunksErrorError failed;
	HostLsn		held;
	HostLsn		kept;
	bool		has;

	if (!txn_runs_dropped(io, database, error) || !txn_state_skipped(io, database, error))
		return false;
	if (!chunks_packs_dropped_behind(HOST_IO_IO_READ_DOORS(io), database, own, &has, &kept, &failed) ||
		(!has && !chunks_packs_dropped_behind_mark(HOST_IO_IO_IO_DOORS(io), database, own, position, &failed)))
	{
		*error = chunks_packs_shared_raised(&failed);
		return false;
	}
	if (!has)
		kept = position;
	if (!store_behind_hold(&held, error))
		return false;
	return held != 0 && held <= kept ? true : store_behind_held(kept, error);
}

/* store_behind_hold returns the point the records hold the WAL from, zero for none. */
bool
store_behind_hold(HostLsn *result, HostError *error)
{
	HostSharedRecord record;
	HostSharedOp load = {.tag = HOST_SHARED_OP_LOAD};

	if (!host_shared_single(&STORE_STORE_STATE_SINGLE_OPS, &record, error))
		return false;
	*result = host_shared_Record_atomic(record, STORE_BEHIND_INDEX, load);
	return true;
}

#ifdef DOLTGRES_TEST_STORE

/* STORE_TESTS_UNWRAP is Result::unwrap's panic text. */
#define STORE_TESTS_UNWRAP "called `Result::unwrap()` on an `Err` value"

/* store_tests_ok asserts a call's success, which unwraps at a line and column. */
static void
store_tests_ok(bool ok, const HostError *error, uint32 line, uint32 col)
{
	if (!ok)
		STD_RESULT_EXPECT_FAILED(line, col, STORE_TESTS_UNWRAP, error, host_Error_Debug_fmt);
}

/* store_tests_chunks_ok asserts a call of chunks' success, which unwraps at a line and column. */
static void
store_tests_chunks_ok(bool ok, const ChunksErrorError *error, uint32 line, uint32 col)
{
	if (!ok)
		STD_RESULT_EXPECT_FAILED(line, col, STORE_TESTS_UNWRAP, error, chunks_error_Error_Debug_fmt);
}

/*
 * store_tests_packs makes a repository's packs by its id in pg_default with a
 * manifest written twice, with the same bytes or with others, so that its
 * record is marked only when they differ.
 */
static ChunksPacksBackendPacks
store_tests_packs(HostIoIo *io, uint32 id, bool differ)
{
	ChunksPacksBackendPacks packs;
	ChunksErrorError failed;

	store_tests_chunks_ok(chunks_packs_open_Packs_create(io, id, HOST_PG_DEFAULT, &packs, &failed), &failed, 141, 87);
	store_tests_chunks_ok(chunks_packs_backend_Packs_write_kept(&packs, io, CHUNKS_PACKS_BACKEND_KEPT_MANIFEST,
																(const uint8 *) "first", 5, &failed), &failed, 142, 56);
	store_tests_chunks_ok(chunks_packs_backend_Packs_write_kept(&packs, io, CHUNKS_PACKS_BACKEND_KEPT_MANIFEST,
																(const uint8 *) (differ ? "other" : "first"), 5,
																&failed), &failed, 143, 88);
	return packs;
}

/* store_tests_even reports whether a repository's manifest's two generations hold the same bytes. */
static bool
store_tests_even(HostIoIo *io, uint32 id)
{
	StdPathBuf	dir = host_tablespace_dir(id, HOST_PG_DEFAULT);
	StdPathBuf	path;
	ChunksErrorError failed;
	ChunksFileFallback fallback;
	StdVec		newest;
	StdVec		previous;
	bool		has;
	bool		has_fallback;
	bool		even;

	std_path_join(dir.bytes.ptr, dir.bytes.len, CHUNKS_PACKS_MANIFEST, strlen(CHUNKS_PACKS_MANIFEST), &path);
	store_tests_chunks_ok(chunks_file_read_kept(HOST_IO_IO_READ_DOORS(io), path.bytes.ptr, path.bytes.len, &has,
												&newest, &has_fallback, &fallback, &failed), &failed, 150, 57);
	if (!has)
		std_option_unwrap_failed(RUST_FILE, 150, 66);
	store_tests_chunks_ok(chunks_file_read_previous(HOST_IO_IO_READ_DOORS(io), path.bytes.ptr, path.bytes.len, &has,
													&previous, &failed), &failed, 151, 48);
	even = has && previous.len == newest.len && memcmp(previous.ptr, newest.ptr, newest.len) == 0;
	if (has)
		std_vec_free_Checked(&previous, 1, 1);
	std_vec_free_Checked(&newest, 1, 1);
	std_vec_free_Checked(&path.bytes, 1, 1);
	std_vec_free_Checked(&dir.bytes, 1, 1);
	return even;
}

/* store_tests_checkpoint runs a checkpoint at a redo point, which unwraps at a line and column. */
static void
store_tests_checkpoint(HostIoIo *io, HostLsn redo, uint32 line, uint32 col)
{
	HostError	error;

	store_tests_ok(store_checkpoint(io, redo, &error), &error, line, col);
}

/* store_tests_segment_eq asserts at a line that the oldest segment kept is the one given, which unwraps at a column. */
static void
store_tests_segment_eq(HostIoIo *io, uint64 segment, uint64 segment_size, uint64 want, uint32 line, uint32 col)
{
	HostError	error;
	uint64		got;

	store_tests_ok(store_kept_segment(io, segment, segment_size, &got, &error), &error, line, col);
	STD_ASSERT_EQ_U64(line, 9, got, want);
}

/* store_tests_kept_redo_eq asserts at a line that the stored redo point is the one given, whose single unwraps at column 43. */
static void
store_tests_kept_redo_eq(uint64 want, uint32 line)
{
	HostSharedRecord record;
	HostSharedOp load = {.tag = HOST_SHARED_OP_LOAD};
	HostError	error;

	store_tests_ok(host_shared_single(&STORE_STORE_STATE_SINGLE_OPS, &record, &error), &error, line, 43);
	STD_ASSERT_EQ_U64(line, 9, host_shared_Record_atomic(record, STORE_KEPT_REDO_INDEX, load), want);
}


/*
 * test_store_tests_a_checkpoint_evens_each_marked_manifest_and_stores_the_last_redo_point:
 * a checkpoint writes the manifest of each repository whose generations
 * differ once more, so both are even after it, and stores the redo point of
 * the last checkpoint completed; with nothing marked after it, the WAL kept
 * is what Postgres keeps.
 */
void
test_store_tests_a_checkpoint_evens_each_marked_manifest_and_stores_the_last_redo_point(void)
{
	SimcTestIo	test_io = simc_io();
	HostIoIo   *io = &test_io.io;
	HostLsn		from;
	HostLsn		to;
	ChunksPacksBackendPacks marked;
	ChunksPacksBackendPacks idle;

	(void) simc_kept_wal_read(&from, &to);
	marked = store_tests_packs(io, 801, true);
	idle = store_tests_packs(io, 802, false);
	STD_ASSERT(163, 9, !store_tests_even(io, 801) && store_tests_even(io, 802), "!even(io, 801) && even(io, 802)");
	simc_checkpointed(77);
	store_tests_checkpoint(io, 99, 165, 28);
	store_tests_kept_eq(RUST_FILE, false, 0, 0, 166, NULL);
	STD_ASSERT(167, 9, store_tests_even(io, 801) && store_tests_even(io, 802), "even(io, 801) && even(io, 802)");
	store_tests_kept_redo_eq(77, 168);
	store_tests_segment_eq(io, 10, 4, 10, 169, 44);
	chunks_packs_backend_Packs_drop(&marked);
	chunks_packs_backend_Packs_drop(&idle);
	simc_TestIo_drop(&test_io);
}

/*
 * test_store_tests_the_wal_is_kept_from_the_stored_redo_point_only_while_a_manifest_is_marked:
 * while a repository's manifest generations differ as the WAL is counted,
 * the WAL is kept from the stored redo point's segment, never past the
 * oldest Postgres keeps; once they are even again, from the oldest Postgres
 * keeps.
 */
void
test_store_tests_the_wal_is_kept_from_the_stored_redo_point_only_while_a_manifest_is_marked(void)
{
	SimcTestIo	test_io = simc_io();
	HostIoIo   *io = &test_io.io;
	ChunksPacksBackendPacks packs;

	simc_checkpointed(40);
	store_tests_checkpoint(io, 60, 180, 28);
	packs = store_tests_packs(io, 803, true);
	store_tests_segment_eq(io, 100, 8, 5, 182, 45);
	store_tests_segment_eq(io, 3, 8, 3, 183, 43);
	simc_checkpointed(90);
	store_tests_checkpoint(io, 120, 185, 29);
	store_tests_segment_eq(io, 100, 8, 100, 186, 45);
	chunks_packs_backend_Packs_drop(&packs);
	simc_TestIo_drop(&test_io);
}

/*
 * test_store_tests_before_the_first_checkpoint_nothing_is_kept_past_what_postgres_keeps:
 * before a run's first checkpoint the stored redo point is zero, which
 * lowers nothing, even with a manifest marked.
 */
void
test_store_tests_before_the_first_checkpoint_nothing_is_kept_past_what_postgres_keeps(void)
{
	SimcTestIo	test_io = simc_io();
	HostIoIo   *io = &test_io.io;
	ChunksPacksBackendPacks packs = store_tests_packs(io, 804, true);

	store_tests_segment_eq(io, 100, 8, 100, 197, 45);
	chunks_packs_backend_Packs_drop(&packs);
	simc_TestIo_drop(&test_io);
}

/* store_tests_checkpointer is the checkpointing actor: a checkpoint at redo point 70. */
static bool
store_tests_checkpointer(void *captures, HostIoIo *io, HostError *error)
{
	(void) captures;
	return store_checkpoint(io, 70, error);
}

/* store_tests_saver is the saving actor: it writes repository 805's manifest once more. */
static bool
store_tests_saver(void *captures, HostIoIo *io, HostError *error)
{
	ChunksPacksBackendPacks packs;
	ChunksErrorError failed;
	bool		ok;

	(void) captures;
	if (!chunks_packs_open_Packs_open(io, 805, HOST_PG_DEFAULT, &packs, &failed))
	{
		*error = chunks_packs_shared_raised(&failed);
		return false;
	}
	ok = chunks_packs_backend_Packs_write_kept(&packs, io, CHUNKS_PACKS_BACKEND_KEPT_MANIFEST, (const uint8 *) "saved",
											   5, &failed);
	if (!ok)
		*error = chunks_packs_shared_raised(&failed);
	chunks_packs_backend_Packs_drop(&packs);
	return ok;
}

/*
 * test_store_tests_a_checkpoint_reads_the_wal_it_keeps_only_while_a_manifest_is_marked:
 * a checkpoint reads the WAL kept for a fallback, from the stored redo point
 * to its own, only while a manifest is still marked after its evening, as a
 * save that writes one during the checkpoint leaves it, and not when its
 * evening left nothing marked.
 */
void
test_store_tests_a_checkpoint_reads_the_wal_it_keeps_only_while_a_manifest_is_marked(void)
{
	SimcTestIo	test_io = simc_io();
	HostIoIo   *io = &test_io.io;
	SimcActor	checkpointer = {store_tests_checkpointer};
	SimcActor	saver = {store_tests_saver};
	SimcStep	steps[] = {{"saver", 5, PG_UINT64_MAX}, {"checkpointer", 12, PG_UINT64_MAX}};
	ChunksPacksBackendPacks packs;
	HostLsn		from;
	HostLsn		to;
	SimcRun		run;
	SimcReport	report;

	(void) simc_kept_wal_read(&from, &to);
	packs = store_tests_packs(io, 805, true);
	chunks_packs_backend_Packs_drop(&packs);
	simc_checkpointed(30);
	store_tests_checkpoint(io, 50, 210, 28);
	store_tests_kept_eq(RUST_FILE, false, 0, 0, 211, "a checkpoint that left nothing marked read the WAL");
	simc_checkpointed(50);
	run = simc_Run_new(1);
	simc_Run_actor(&run, "checkpointer", 12, checkpointer);
	simc_Run_actor(&run, "saver", 5, saver);
	simc_Run_until(&run, "checkpointer", 12, "doltgres-store-evened");
	simc_Run_script(&run, steps, lengthof(steps));
	report = simc_Run_finish(run);
	store_tests_ended(RUST_FILE, &report, 223, 9);
	simc_Report_drop(&report);
	store_tests_kept_eq(RUST_FILE, true, 50, 70, 229, NULL);
	simc_TestIo_drop(&test_io);
}

/*
 * test_store_tests_a_checkpoint_warns_of_a_manifest_it_cant_write_once_more_and_evens_the_others:
 * a checkpoint that can't write one repository's manifest once more, its
 * newest damaged, warns of it once with Postgres' data-corrupted SQLSTATE,
 * naming the database, evens the others, stores the redo point, and
 * completes, and the damaged repository's record stays marked, keeping its
 * WAL.
 */
void
test_store_tests_a_checkpoint_warns_of_a_manifest_it_cant_write_once_more_and_evens_the_others(void)
{
	SimcTestIo	test_io = simc_io();
	HostIoIo   *io = &test_io.io;
	ChunksPacksBackendPacks damaged = store_tests_packs(io, 806, true);
	ChunksPacksBackendPacks other = store_tests_packs(io, 807, true);
	StdPathBuf	dir = host_tablespace_dir(806, HOST_PG_DEFAULT);
	StdPathBuf	path;
	StdIoError	io_error;
	StdVec		bytes;
	StdVec		warnings;

	std_path_join(dir.bytes.ptr, dir.bytes.len, CHUNKS_PACKS_MANIFEST, strlen(CHUNKS_PACKS_MANIFEST), &path);
	if (!std_fs_read(path.bytes.ptr, path.bytes.len, &bytes, &io_error))
		STD_RESULT_EXPECT_FAILED(241, 46, STORE_TESTS_UNWRAP, &io_error, std_io_Error_Debug_fmt);
	std_index_check(0, bytes.len, RUST_FILE, 242, 9);
	STD_VEC_AT(&bytes, uint8, 0) ^= 0xff;
	if (!std_fs_write(path.bytes.ptr, path.bytes.len, bytes.ptr, bytes.len, &io_error))
		STD_RESULT_EXPECT_FAILED(243, 38, STORE_TESTS_UNWRAP, &io_error, std_io_Error_Debug_fmt);
	std_vec_free_Checked(&bytes, 1, 1);
	warnings = simc_take_warnings();
	store_tests_Warnings_drop(&warnings);
	simc_checkpointed(20);
	store_tests_checkpoint(io, 40, 246, 28);
	warnings = simc_take_warnings();
	store_tests_warned_once(RUST_FILE, &warnings, "database 806", 248);
	STD_ASSERT(252, 9, store_tests_even(io, 807), "even(io, 807)");
	store_tests_kept_redo_eq(20, 253);
	store_tests_segment_eq(io, 100, 8, 2, 254, 45);
	store_tests_kept_eq(RUST_FILE, true, 20, 40, 255, NULL);
	std_vec_free_Checked(&path.bytes, 1, 1);
	std_vec_free_Checked(&dir.bytes, 1, 1);
	chunks_packs_backend_Packs_drop(&damaged);
	chunks_packs_backend_Packs_drop(&other);
	simc_TestIo_drop(&test_io);
}

/* store_tests_stand_eq asserts at a line that a read ending at 55 stands on the timeline and up to the position given. */
static void
store_tests_stand_eq(const HostWalStand *stood, uint32 timeline, HostLsn upto, uint32 line)
{
	uint32		got_timeline;
	HostLsn		got_upto;

	store_stand(stood, 55, &got_timeline, &got_upto);
	if (got_timeline != timeline || got_upto != upto)
	{
		StdTupleRef left = {2, {STD_ITEM(&got_timeline, std_u32_Debug_fmt), STD_ITEM(&got_upto, std_u64_Debug_fmt)}};
		StdTupleRef right = {2, {STD_ITEM(&timeline, std_u32_Debug_fmt), STD_ITEM(&upto, std_u64_Debug_fmt)}};

		std_assert_failed(RUST_FILE, line, 9, "==", &left, std_tuple_Debug_fmt, &right, std_tuple_Debug_fmt, NULL);
	}
}

/*
 * test_store_tests_a_read_of_the_kept_wal_stands_where_the_servers_wal_does:
 * a read of the kept WAL stands on the insertion timeline up to the flushed
 * position once recovery has ended, on replay's timeline up to its position
 * while WAL is replayed, on the insertion timeline once recovery's end has
 * set it, and on recovery's target timeline up to the read's own end before
 * replay begins.
 */
void
test_store_tests_a_read_of_the_kept_wal_stands_where_the_servers_wal_does(void)
{
	HostWalStand ended = {.insertion_timeline = 3, .flushed = 90, .target_timeline = 3};
	HostWalStand replaying = {.recovering = true, .replayed = 70, .replayed_timeline = 2, .target_timeline = 4};
	HostWalStand set = replaying;
	HostWalStand begun = replaying;

	store_tests_stand_eq(&ended, 3, 90, 272);
	store_tests_stand_eq(&replaying, 2, 70, 281);
	set.insertion_timeline = 4;
	store_tests_stand_eq(&set, 4, 70, 282);
	begun.replayed = 0;
	begun.replayed_timeline = 0;
	store_tests_stand_eq(&begun, 4, 55, 283);
}

/* store_tests_dropping_t is the dropping case's checkpoint under a failed allocation: its I/O, whether it finished, and its error. */
typedef struct store_tests_dropping_t
{
	HostIoIo   *io;
	bool		finished;
	HostError	error;
} store_tests_dropping_t;

/* store_tests_dropping_body runs the dropping case's checkpoint, recording whether it returned and its error. */
static void
store_tests_dropping_body(void *captures)
{
	store_tests_dropping_t *c = captures;

	c->finished = store_checkpoint(c->io, 70, &c->error);
}

/*
 * A checkpoint whose drop of the kept generations fails at any allocation,
 * by an error or an unwind, ends the collection the drop began, so that the
 * collecting word is back and no base backup waits on it (bugs row 502).
 */
void
test_store_tests_a_checkpoint_that_fails_dropping_the_kept_generations_ends_its_collection(void)
{
	SimcTestIo	test_io = simc_io();
	HostIoIo   *io = &test_io.io;
	ChunksPacksBackendPacks first = store_tests_packs(io, 806, false);
	ChunksPacksBackendPacks second = store_tests_packs(io, 807, false);
	uint64		collecting = simc_collecting();
	bool		failed = false;

	for (uint64 n = 1;; n++)
	{
		store_tests_dropping_t dropping = {.io = io};
		StdCaught	caught;
		bool		unwound;

		STD_ASSERT(__LINE__, 9, n < 65536, "a checkpoint fails at fewer than 65536 points");
		simc_fail_allocation(n);
		unwound = !std_catch_unwind(store_tests_dropping_body, &dropping, &caught);
		simc_fail_allocation(0);
		if (unwound)
			std_Caught_drop_Checked(&caught);
		else if (!dropping.finished)
			host_Error_drop(&dropping.error);
		STD_ASSERT(__LINE__, 9, simc_collecting() == collecting, "a failed checkpoint left its collection begun");
		if (!unwound && dropping.finished)
			break;
		failed = true;
	}
	STD_ASSERT(__LINE__, 9, failed, "no allocation of a checkpoint failed");
	chunks_packs_backend_Packs_drop(&first);
	chunks_packs_backend_Packs_drop(&second);
	simc_TestIo_drop(&test_io);
}

#endif							/* DOLTGRES_TEST_STORE */
