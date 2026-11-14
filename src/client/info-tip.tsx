import React from 'react'
import { Tooltip, IconInfoOutlineRegular } from '@deepseek-ai/dsh-client-ui-primitives'
export function InfoTip({ label, children }: { label: string; children: string }) {
  return <Tooltip label={children} openOnClick portal side="bottom" maxWidth={320}>
    <button type="button" className="dfg-info" aria-label={label}><IconInfoOutlineRegular size={14} /></button>
  </Tooltip>
}
