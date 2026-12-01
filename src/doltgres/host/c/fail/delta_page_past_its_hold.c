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
 * delta_page_past_its_hold: a page of the delta used past the hold that opened it is refused by
 * the capability analysis, since after the hold ends the page may be freed
 * (bugs row 538).
 */
#include "postgres.h"

#include "doltgres/host/delta.h"

/* delta_page_past_its_hold_case reads a page's filled bytes after its hold ends. */
extern uint64 delta_page_past_its_hold_case(HostIoIo *io, HostDeltaPagePage name, HostError *error);

uint64
delta_page_past_its_hold_case(HostIoIo *io, HostDeltaPagePage name, HostError *error)
{
	HostDeltaHold hold;
	HostDeltaPageRef page;

	if (!host_delta_hold(io, &hold, error))
		return 0;
	if (!host_delta_Hold_page(&hold, name, &page, error))
	{
		host_delta_Hold_drop(&hold);
		return 0;
	}
	host_delta_Hold_drop(&hold);
	return host_delta_PageRef_filled(&page);
}
