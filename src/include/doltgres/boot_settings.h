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
 * The settings a fold runs user code under (design item 6).
 */
#ifndef DOLTGRES_BOOT_SETTINGS_H
#define DOLTGRES_BOOT_SETTINGS_H

/*
 * doltgres_boot_settings sets every user-settable setting to its built-in
 * default at the caller's GUC nest level.
 */
extern void doltgres_boot_settings(void);

#endif							/* DOLTGRES_BOOT_SETTINGS_H */
