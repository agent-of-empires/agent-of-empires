import { setLiveDebugStored, useLiveDebugStored } from "../../lib/liveDebug";
import { CARD, SECTION_HEADING } from "../../lib/surfaces";
import { ToggleField } from "./FormFields";

export function LiveDebugSetting() {
  const on = useLiveDebugStored();
  return (
    <div>
      <h3 className={`${SECTION_HEADING} mb-2.5`}>Diagnostics</h3>
      <div className={`${CARD} py-4`}>
        <ToggleField
          label="Terminal debug overlay"
          description="On this device only, the phone terminal shows its viewport geometry, stream stats and an input event trace, for bug reports."
          checked={on}
          onChange={setLiveDebugStored}
        />
      </div>
    </div>
  );
}
