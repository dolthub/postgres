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
 * delta_page_unrequired: a helper that uses a page of the delta without requiring the delta
 * hold is refused by the capability analysis, so every helper given a page
 * passes the requirement to its callers (bugs row 538).
 */
#include "postgres.h"

#include "doltgres/host/delta.h"

/* delta_page_unrequired_case reads a page's filled bytes with no hold required. */
extern uint64 delta_page_unrequired_case(const HostDeltaPageRef *page);

uint64
delta_page_unrequired_case(const HostDeltaPageRef *page)
{
	return host_delta_PageRef_filled(page);
}
