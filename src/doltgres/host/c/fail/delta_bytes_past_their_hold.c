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
 * delta_bytes_past_their_hold: bytes a page of the delta lent, read past the hold that opened the
 * page, are refused by the capability analysis, since after the hold ends
 * the page may be freed (bugs row 538).
 */
#include "postgres.h"

#include "doltgres/host/delta.h"

/* delta_bytes_past_their_hold_case reads a page's lent bytes after their hold ends. */
extern StdBytes delta_bytes_past_their_hold_case(HostIoIo *io, HostDeltaPagePage name, HostError *error);

StdBytes
delta_bytes_past_their_hold_case(HostIoIo *io, HostDeltaPagePage name, HostError *error)
{
	HostDeltaHold hold;
	HostDeltaPageRef page;
	HostDeltaLent lent;
	StdBytes	none = {0};

	if (!host_delta_hold(io, &hold, error))
		return none;
	if (!host_delta_Hold_page(&hold, name, &page, error) || !host_delta_PageRef_bytes(&page, 0, 8, &lent, error))
	{
		host_delta_Hold_drop(&hold);
		return none;
	}
	host_delta_Hold_drop(&hold);
	return host_delta_Lent_Deref_deref(&lent);
}
