import { useCallback, useEffect, useRef, useState } from 'react'
import type { Analysis, Output } from '../../../../vendor/dubias/types'

type Response = { id: number; result?: Analysis; error?: string }

/** Keep one verified detector in this tab only. Never race prior edits or an old slot. */
export function useScorer() {
  const worker = useRef<Worker | null>(null)
  const ticket = useRef(0)
  const timer = useRef<number | undefined>(undefined)
  const [scoring, setScoring] = useState(false)
  const [result, setResult] = useState<Analysis | null>(null)
  const [failure, setFailure] = useState('')
  const stop = useCallback(() => {
    ++ticket.current
    window.clearTimeout(timer.current)
    worker.current?.terminate()
    worker.current = null
  }, [])
  useEffect(() => stop, [stop])
  const reset = useCallback(() => {
    if (timer.current !== undefined) stop()
    setScoring(false)
    setResult(null)
    setFailure('')
  }, [stop])
  function score(samples: Output[]) {
    reset()
    const id = ++ticket.current
    const fail = (message: string) => {
      if (ticket.current !== id) return
      stop()
      setFailure(message)
      setScoring(false)
    }
    try {
      const w = (worker.current ??= new Worker(
        new URL('./score.worker.ts', import.meta.url),
        { type: 'module' }
      ))
      setScoring(true)
      timer.current = window.setTimeout(
        () => fail('读取指纹库或评分超时，请重试。'),
        60000
      )
      w.onerror = (event) => {
        event.preventDefault()
        fail('无法启动评分器，请刷新页面后再试。')
      }
      w.onmessageerror = () => fail('无法读取评分结果，请重新评分。')
      w.onmessage = ({ data }: MessageEvent<Response>) => {
        if (ticket.current !== id || data.id !== id) return
        if (!data.result) return fail(data.error || '没有返回评分结果。')
        window.clearTimeout(timer.current)
        timer.current = undefined
        setScoring(false)
        setResult(data.result)
      }
      w.postMessage({ id, outputs: samples })
    } catch {
      fail('当前浏览器无法启动指纹评分器。')
    }
  }
  return { score, reset, result, scoring, failure }
}
