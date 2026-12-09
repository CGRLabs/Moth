import type { DownloadSnapshot } from '@shared/types.js'
import { Modal } from './Modal.js'

interface Props {
  download: DownloadSnapshot
  onClose: () => void
  onRemove: (deleteCompletedFile: boolean) => void
}

export function RemoveDownloadDialog({ download, onClose, onRemove }: Props): React.ReactElement {
  return (
    <Modal
      title="Remove download?"
      subtitle={download.filename}
      onClose={onClose}
      footer={
        <>
          <button
            type="button"
            onClick={onClose}
            className="rounded-lg border border-line px-3 py-2 text-[11px] font-medium text-ink-2 transition-colors hover:bg-[color:var(--surface-3)]"
          >
            Keep download
          </button>
          <button
            type="button"
            onClick={() => onRemove(false)}
            className="rounded-lg bg-brand-600 px-3 py-2 text-[11px] font-semibold text-on-brand transition-colors hover:bg-brand-700"
          >
            Remove download
          </button>
        </>
      }
    >
      <p className="text-[12px] leading-relaxed text-ink-2">
        This removes the item from Moth. Any unfinished partial data will be deleted because it can no
        longer be resumed after removal.
      </p>
    </Modal>
  )
}
