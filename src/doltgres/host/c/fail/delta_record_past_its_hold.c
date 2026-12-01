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
 * delta_record_past_its_hold: a record the delta's epochs free, read past the hold that opened it,
 * is refused by the capability analysis, since after the hold ends the
 * record may be freed (bugs row 538).
 */
#include "postgres.h"

#include "doltgres/host/delta.h"

/* delta_record_past_its_hold_case loads a record's atomic after its hold ends. */
extern uint64 delta_record_past_its_hold_case(HostIoIo *io, const HostSharedAgedOps *s, uint64 location,
											  HostError *error);

uint64
delta_record_past_its_hold_case(HostIoIo *io, const HostSharedAgedOps *s, uint64 location, HostError *error)
{
	HostDeltaHold hold;
	HostDeltaRecord record;
	HostSharedOp load = {.tag = HOST_SHARED_OP_LOAD};

	if (!host_delta_hold(io, &hold, error))
		return 0;
	if (!host_delta_Hold_record(&hold, s, location, &record, error))
	{
		host_delta_Hold_drop(&hold);
		return 0;
	}
	host_delta_Hold_drop(&hold);
	return host_delta_Record_atomic(record, 0, load);
}
