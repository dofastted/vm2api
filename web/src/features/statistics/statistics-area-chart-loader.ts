import type { ComponentType } from 'react'
import type { StatisticsAreaChartProps } from './statistics-area-chart'

type AreaChartComponent = ComponentType<StatisticsAreaChartProps>
type AreaChartModule = { default: AreaChartComponent }
type AreaChartImporter = () => Promise<AreaChartModule>

const defaultImporter: AreaChartImporter = () =>
  import('./statistics-area-chart')

let importer: AreaChartImporter = defaultImporter
let resolvedAreaChart: AreaChartComponent | null = null
let areaChartPromise: Promise<AreaChartModule> | null = null

export function getResolvedStatisticsAreaChart(): AreaChartComponent | null {
  return resolvedAreaChart
}

export function preloadStatisticsAreaChart(): Promise<AreaChartModule> {
  if (!areaChartPromise) {
    const pending = importer()
      .then((m) => {
        resolvedAreaChart = m.default
        return m
      })
      .catch((error) => {
        if (areaChartPromise === pending) {
          areaChartPromise = null
        }
        throw error
      })
    areaChartPromise = pending
  }
  return areaChartPromise
}

/** Silent background warm-up so preload failures never cause unhandled rejections. */
export function warmStatisticsAreaChart(): Promise<void> {
  return preloadStatisticsAreaChart()
    .then(() => undefined)
    .catch(() => undefined)
}

export function setStatisticsAreaChartImporterForTest(
  nextImporter: AreaChartImporter
) {
  importer = nextImporter
  resolvedAreaChart = null
  areaChartPromise = null
}

export function resetStatisticsAreaChartLoaderForTest() {
  importer = defaultImporter
  resolvedAreaChart = null
  areaChartPromise = null
}
