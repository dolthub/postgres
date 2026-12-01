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
 * 573).
 */
#ifndef DOLTGRES_DOLTGRES_COPYING_H
#define DOLTGRES_DOLTGRES_COPYING_H

#ifndef FRONTEND

#include "doltgres/pg/lib.h"

extern bool doltgres_copying_request(const PgMayRaise *raise, PgPgError *error);
extern void doltgres_copying_initialize(void);
extern bool doltgres_copying_register(const PgMayRaise *raise, uint32 database, bool *registered,
									  PgPgError *error);
extern void doltgres_copying_unregister(void);
extern bool doltgres_copying_replaying(const PgMayRaise *raise, uint32 database, uint64 end, PgPgError *error);

#endif							/* FRONTEND */

#endif							/* DOLTGRES_DOLTGRES_COPYING_H */
