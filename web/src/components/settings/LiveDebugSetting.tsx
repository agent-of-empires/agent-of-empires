import { setLiveDebugStored, useLiveDebugStored } from "../../lib/liveDebug";
import { CAPTION, CARD } from "../../lib/surfaces";
import { ToggleField } from "./FormFields";

export function LiveDebugSetting() {
  const on = useLiveDebugStored();
  return (
    <div className="space-y-4">
      <h4 className={CAPTION}>Diagnostics</h4>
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
