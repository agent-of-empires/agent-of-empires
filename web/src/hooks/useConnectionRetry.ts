import { useCallback } from "react";

/** Try again on the unreachable banner: redial the status stream, then read the list now. The redial's own resync
 *  would queue behind a read that may be hanging; `retryList` drops that read instead. */
export function useConnectionRetry(reconnectStream: () => void, retryList: () => void): () => void {
  return useCallback(() => {
    reconnectStream();
    retryList();
  }, [reconnectStream, retryList]);
}
