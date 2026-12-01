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
 * delta_page_past_its_kept_hold: a page of the delta used past the drop of a hold a frame keeps is
 * refused by the capability analysis even though the hold was marked held
 * earlier in the function (bugs row 538).
 */
#include "postgres.h"

#include "doltgres/host/delta.h"

/* DeltaPagePastItsKeptHoldFrame is the case's frame: the hold it keeps, while live. */
typedef struct DeltaPagePastItsKeptHoldFrame
{
	HostDeltaHold hold;
	bool		hold_live;
} DeltaPagePastItsKeptHoldFrame;

/* delta_page_past_its_kept_hold_case reads a page's filled bytes after its frame's kept hold ends. */
extern uint64 delta_page_past_its_kept_hold_case(DeltaPagePastItsKeptHoldFrame *frame, HostIoIo *io,
												 HostDeltaPagePage name, HostError *error);

uint64
delta_page_past_its_kept_hold_case(DeltaPagePastItsKeptHoldFrame *frame, HostIoIo *io, HostDeltaPagePage name,
								   HostError *error)
{
	HostDeltaPageRef page;

	if (!host_delta_hold(io, &frame->hold, error))
		return 0;
	frame->hold_live = true;
	host_delta_Hold_keep(&frame->hold);
	host_delta_Hold_held(&frame->hold);
	if (!host_delta_Hold_page(&frame->hold, name, &page, error))
		return 0;
	frame->hold_live = false;
	host_delta_Hold_drop(&frame->hold);
	return host_delta_PageRef_filled(&page);
}
