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
 * The fold workers' registrations and a replayed file copy's word (bugs row
 * 573), the fork's own: a fold worker registers the database it connects to,
 * and the startup process, before it replays a file copy that reads a
 * database's directory, holds new fold workers of that database off until
 * replay passes the copy's record and ends the registered ones, so none
 * writes into the directory the copy reads.
 */
#ifndef FRONTEND
#include "postgres.h"

#include "doltgres/doltgres/copying.h"
#include "doltgres/shmem/lib.h"
#include "pg_calls.h"

/*
 * DOLTGRES_COPYING_NAP is the startup process's sleep between its checks for
 * the ended workers, in ms, as ResolveRecoveryConflictWithDatabase's.
 */
#define DOLTGRES_COPYING_NAP 10

/* DoltgresCopyingSlot is a process's registration: its pid, 0 for none, and the database it connects to. */
typedef struct DoltgresCopyingSlot
{
	int32		pid;
	uint32		database;
} DoltgresCopyingSlot;

/*
 * DoltgresCopyingRegion is the region: the lock both sides take, the database
 * a replayed file copy reads, 0 for none, with the copy record's end, and a
 * slot for each process, by its number.
 */
typedef struct DoltgresCopyingRegion
{
	LWLock		lock;
	uint32		database;
	uint64		end;
	uint32		slots;
	DoltgresCopyingSlot slot[FLEXIBLE_ARRAY_MEMBER];
} DoltgresCopyingRegion;

/* doltgres_copying_region returns the region as this process maps it. */
static DoltgresCopyingRegion *
doltgres_copying_region(void)
{
	return (DoltgresCopyingRegion *) pg_calls_copying_base();
}

/* doltgres_copying_request asks Postgres for the region, in the postmaster's request callback. */
bool
doltgres_copying_request(const PgMayRaise *raise, PgPgError *error)
{
	return pg_calls_request_copying(raise, offsetof(DoltgresCopyingRegion, slot) +
									(size_t) pg_calls_max_procs() * sizeof(DoltgresCopyingSlot), error);
}

/* doltgres_copying_initialize sets the region up in the postmaster's initialization callback, every slot free. */
void
doltgres_copying_initialize(void)
{
	DoltgresCopyingRegion *region = doltgres_copying_region();

	pg_calls_lwlock_initialize(&region->lock, shmem_tranche(DOLTGRES_TRANCHE_SHMEM));
	region->database = 0;
	region->end = 0;
	region->slots = (uint32) pg_calls_max_procs();
	memset(region->slot, 0, (size_t) region->slots * sizeof(DoltgresCopyingSlot));
}

/*
 * doltgres_copying_register registers this process as a fold worker of a
 * database it is about to connect to, unless a replayed file copy reads the
 * database and replay hasn't passed its record, which it answers by
 * registering nothing: under the lock, so the startup process either finds
 * the registration and ends the process or the process finds the word.
 */
bool
doltgres_copying_register(const PgMayRaise *raise, uint32 database, bool *registered, PgPgError *error)
{
	DoltgresCopyingRegion *region = doltgres_copying_region();
	uint32		timeline;
	uint64		replayed = pg_calls_replay_read(&timeline);

	if (!pg_calls_lwlock_acquire(raise, &region->lock, LW_EXCLUSIVE, error))
		return false;
	*registered = region->database != database || replayed >= region->end;
	if (*registered)
	{
		DoltgresCopyingSlot *slot = &region->slot[pg_calls_my_proc_number()];

		slot->pid = pg_calls_my_proc_pid();
		slot->database = database;
	}
	pg_calls_lwlock_release(&region->lock);
	return true;
}

/* doltgres_copying_unregister takes this process's registration back, at its exit. */
void
doltgres_copying_unregister(void)
{
	DoltgresCopyingRegion *region = doltgres_copying_region();

	pg_calls_lwlock_acquire_sure(&region->lock, LW_EXCLUSIVE);
	region->slot[pg_calls_my_proc_number()].pid = 0;
	pg_calls_lwlock_release(&region->lock);
}

/*
 * doltgres_copying_replaying sets the word to a database a replayed file copy
 * reads and its record's end, then ends the fold workers registered for the
 * database, sending each SIGTERM and sleeping between checks until none is
 * left, as ResolveRecoveryConflictWithDatabase ends a dropped database's
 * sessions.
 */
bool
doltgres_copying_replaying(const PgMayRaise *raise, uint32 database, uint64 end, PgPgError *error)
{
	DoltgresCopyingRegion *region = doltgres_copying_region();

	if (!pg_calls_lwlock_acquire(raise, &region->lock, LW_EXCLUSIVE, error))
		return false;
	region->database = database;
	region->end = end;
	pg_calls_lwlock_release(&region->lock);
	for (;;)
	{
		bool		left = false;

		if (!pg_calls_lwlock_acquire(raise, &region->lock, LW_SHARED, error))
			return false;
		for (uint32 at = 0; at < region->slots; at++)
		{
			const DoltgresCopyingSlot *slot = &region->slot[at];

			if (slot->pid != 0 && slot->database == database)
			{
				pg_calls_terminate(slot->pid);
				left = true;
			}
		}
		pg_calls_lwlock_release(&region->lock);
		if (!left)
			return true;
		if (!pg_calls_latch_sleep(raise, DOLTGRES_COPYING_NAP, error))
			return false;
	}
}

#endif							/* FRONTEND */
