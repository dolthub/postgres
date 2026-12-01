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
 * The settings a fold runs user code under (design item 6): every
 * user-settable setting at its built-in default, for a fold worker's fold and
 * VACUUM's alike.
 */

#include "postgres.h"

#include "doltgres/boot_settings.h"
#include "utils/guc.h"
#include "utils/guc_tables.h"

/*
 * doltgres_boot_settings sets every user-settable setting to its built-in
 * default at the caller's GUC nest level, lc_messages at C because its
 * built-in empty value, the environment's locale, is one only the server's
 * start may set.
 */
void
doltgres_boot_settings(void)
{
	int			count;
	struct config_generic **vars = get_guc_variables(&count);

	for (int at = 0; at < count; at++)
	{
		struct config_generic *var = vars[at];
		const char *value = NULL;
		char		number[64];

		if ((var->context != PGC_SUSET && var->context != PGC_USERSET) || (var->flags & GUC_NO_RESET_ALL))
			continue;
		switch (var->vartype)
		{
			case PGC_BOOL:
				value = var->_bool.boot_val ? "on" : "off";
				break;
			case PGC_INT:
				snprintf(number, sizeof(number), "%d", var->_int.boot_val);
				value = number;
				break;
			case PGC_REAL:
				snprintf(number, sizeof(number), "%.17g", var->_real.boot_val);
				value = number;
				break;
			case PGC_STRING:
				value = strcmp(var->name, "lc_messages") == 0 ? "C" : var->_string.boot_val;
				break;
			case PGC_ENUM:
				value = config_enum_lookup_by_value(var, var->_enum.boot_val);
				break;
		}
		if (value != NULL)
			(void) set_config_option(var->name, value, PGC_SUSET, PGC_S_SESSION, GUC_ACTION_SAVE, true, ERROR, false);
	}
}
