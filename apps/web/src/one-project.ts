// SPDX-License-Identifier: Apache-2.0
/** Pages find their project in the installation's one project, unless
 *  another package registered where projects come from. Imported by the
 *  pages, and by a test after its mocks. */
import { ONE_PROJECT } from './ProjectPicker'
import { registerProjectSource } from './registry'

registerProjectSource(ONE_PROJECT, true)
