import type { ComponentType } from 'react'
import type { StatisticsAreaChartProps } from './statistics-area-chart'

type AreaChartComponent = ComponentType<StatisticsAreaChartProps>

let resolvedAreaChart: AreaChartComponent | null = null
let areaChartPromise: Promise<{ default: AreaChartComponent }> | null = null

export function getResolvedStatisticsAreaChart(): AreaChartComponent | null {
  return resolvedAreaChart
}

export function preloadStatisticsAreaChart() {
  if (!areaChartPromise) {
    areaChartPromise = import('./statistics-area-chart').then((m) => {
      resolvedAreaChart = m.default
      return m
    })
  }
  return areaChartPromise
}
