/*############################################################################
  # Copyright (C) Intel Corporation
  #
  # SPDX-License-Identifier: MIT
  ############################################################################*/

#include "src/mfx_config_interface/mfx_config_interface.h"

namespace MFX_CONFIG_INTERFACE {

// leave table formatting alone
// clang-format off

// Dispatcher-level implementation of mfxConfigInterface.
// Current implementation is stateless (string API only) so set Context to a special key.
// We could replace Context with pointer to mfxSession (or some object within mfxSession)
//   if future extensions require access to the session state.
// The application is not permitted to modify or dereference Context (see struct definition)
//   so we can set this to whatever we need.
const mfxConfigInterface g_dispatcher_mfxConfigInterface = {
    MFX_CONFIG_INTERFACE_CONTEXT,               // Context
    { { 0, 1 } },                               // Version

    MFX_CONFIG_INTERFACE::ExtSetParameter,      // SetParameter (callback function)

    {},                                         // reserved
};

// end table formatting
// clang-format on

// callback function - set mfxConfigInterface::SetParameter to this
// this has to be static since it's returned as function pointer, so cast session to _mfxSession
// to access session-specific state (current implementation is stateless)
mfxStatus ExtSetParameter(struct mfxConfigInterface * /*config_interface*/,
                          const mfxU8 * /*key*/,
                          const mfxU8 * /*value*/,
                          mfxStructureType /*struct_type*/,
                          mfxHDL /*structure*/,
                          mfxExtBuffer * /*ext_buffer*/) {
    // OpenUUYC configures QSV strictly via typed mfxVideoParam structs, never the string API.
    return MFX_ERR_UNSUPPORTED;
}

} // namespace MFX_CONFIG_INTERFACE
