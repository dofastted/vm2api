import test from 'node:test'
import assert from 'node:assert/strict'
import {
  downloadReleaseKernel,
  isAllowedKernelUrl,
  listKernelReleaseVersions,
  parseCragPayloadTag,
  selectKernelAsset,
  selectCliNodeAsset,
  fetchKernelReleaseMetadata,
  selectReleaseAsset,
  CRAG_V2_RELEASE_ASSET,
} from '../../src/lib/admin/release-kernel.mjs'

test('GitHub refuses CRAG metadata, release paths and opaque API assets for both architectures', async () => {
  const fetchImpl = () => assert.fail('CRAG must never query GitHub')
  for (const tag of ['', 'v3.0.5', 'payload-2026.11.15-crag-3.0.5']) {
    await assert.rejects(fetchKernelReleaseMetadata({ kernel: 'crag', tag, fetchImpl }), { code: 'kernel_source_invalid' })
    for (const arch of ['amd64', 'arm64']) {
      const name = `crag-v2-licensed-${arch}.tar.gz`
      const browser = `https://github.com/dofastted/vm2api/releases/download/${tag}/${name}`
      const url = 'https://api.github.com/repos/dofastted/vm2api/releases/assets/1'
      assert.equal(isAllowedKernelUrl(browser, { crag: true }), false)
      assert.equal(isAllowedKernelUrl(browser), false)
      const picked = selectReleaseAsset(
        { tag_name: 'v3.0.5', assets: [{ name, size: 10, browser_download_url: browser, url }] },
        { name, maxBytes: 100, missingCode: 'missing', tooLargeCode: 'large' },
      )
      assert.equal(picked.ok, false)
    }
  }
})

function fakeElf64Amd64() {
  const buf = Buffer.alloc(64)
  buf[0] = 0x7f
  buf[1] = 0x45
  buf[2] = 0x4c
  buf[3] = 0x46
  buf[4] = 2
  buf[5] = 1
  buf.writeUInt16LE(3, 16)
  buf.writeUInt16LE(62, 18)
  return buf
}

test('selectKernelAsset accepts only the kin-kernel GitHub asset', () => {
  const picked = selectKernelAsset({
    tag_name: 'v1.3.2',
    assets: [
      { name: 'kin-worker', url: 'https://api.github.com/repos/dofastted/vm2api/releases/assets/1' },
      {
        name: 'kin-kernel',
        size: 64,
        url: 'https://api.github.com/repos/dofastted/vm2api/releases/assets/9',
        browser_download_url: 'https://evil.example/kin-kernel',
      },
    ],
  })
  assert.equal(picked.ok, true)
  assert.equal(picked.tag, 'v1.3.2')
  assert.equal(picked.url, 'https://api.github.com/repos/dofastted/vm2api/releases/assets/9')
  assert.equal(selectKernelAsset({ tag_name: 'v1.3.2', assets: [] }).code, 'kernel_asset_missing')
  assert.equal(
    selectCliNodeAsset({
      tag_name: 'v1.3.2',
      assets: [
        {
          name: 'cli-node',
          size: 64,
          url: 'https://api.github.com/repos/dofastted/vm2api/releases/assets/8',
        },
      ],
    }).asset,
    'cli-node',
  )
  assert.equal(selectCliNodeAsset({ tag_name: 'v1.3.2', assets: [] }).code, 'cli_node_asset_missing')
  assert.equal(
    selectKernelAsset({
      tag_name: 'v1.3.2',
      assets: [{ name: 'kin-kernel', size: 64, url: 'https://evil.example/kin-kernel' }],
    }).code,
    'kernel_asset_url',
  )
  assert.equal(
    selectKernelAsset({
      tag_name: 'v1.3.2',
      assets: [
        {
          name: 'kin-kernel',
          size: 33 * 1024 * 1024,
          url: 'https://api.github.com/repos/dofastted/vm2api/releases/assets/9',
        },
      ],
    }).code,
    'kernel_too_large',
  )
})

test('kernel download follows GitHub asset redirects and refuses other hosts', async () => {
  assert.equal(isAllowedKernelUrl('http://api.github.com/repos/dofastted/vm2api/releases/latest'), false)
  assert.equal(isAllowedKernelUrl('https://api.github.com/repos/dofastted/vm2api/releases/tags/v1.2.3'), true)
  assert.equal(isAllowedKernelUrl('https://evil.example/kin-kernel', { redirect: true }), false)
  const elf = fakeElf64Amd64()
  const seen = []
  const fetched = await downloadReleaseKernel({
    tag: '1.2.3',
    fetchImpl: async (url, opts) => {
      seen.push(String(url))
      assert.equal(opts.redirect, 'manual')
      if (String(url).endsWith('/releases/tags/v1.2.3')) {
        return new Response(
          JSON.stringify({
            tag_name: 'v1.2.3',
            assets: [
              {
                name: 'kin-kernel',
                size: elf.length,
                browser_download_url: 'https://github.com/dofastted/vm2api/releases/download/v1.2.3/kin-kernel',
              },
              {
                name: 'cli-node',
                size: elf.length,
                browser_download_url: 'https://github.com/dofastted/vm2api/releases/download/v1.2.3/cli-node',
              },
              {
                name: 'cc-node',
                size: elf.length,
                browser_download_url: 'https://github.com/dofastted/vm2api/releases/download/v1.2.3/cc-node',
              },
              {
                name: 'kin-kernel-crag',
                size: elf.length,
                browser_download_url: 'https://github.com/dofastted/vm2api/releases/download/v1.2.3/kin-kernel-crag',
              },
            ],
          }),
          { status: 200 },
        )
      }
      if (String(url) === 'https://github.com/dofastted/vm2api/releases/download/v1.2.3/kin-kernel') {
        return new Response(null, {
          status: 302,
          headers: {
            location: 'https://release-assets.githubusercontent.com/github-production-release-asset/kin-kernel',
          },
        })
      }
      if (String(url).includes('release-assets.githubusercontent.com')) {
        assert.equal(opts.headers.Authorization, undefined)
        return new Response(elf, { status: 200 })
      }
      if (
        String(url) === 'https://github.com/dofastted/vm2api/releases/download/v1.2.3/cli-node' ||
        String(url) === 'https://github.com/dofastted/vm2api/releases/download/v1.2.3/cc-node' ||
        String(url) === 'https://github.com/dofastted/vm2api/releases/download/v1.2.3/kin-kernel-crag'
      ) {
        return new Response(elf, { status: 200 })
      }
      throw new Error(`unexpected ${url}`)
    },
  })
  assert.equal(fetched.ok, true, fetched.error)
  assert.equal(fetched.tag, 'v1.2.3')
  assert.ok(Buffer.from(fetched.bytes).equals(elf))
  assert.ok(Buffer.from(fetched.cliNode.bytes).equals(elf))
  assert.ok(Buffer.from(fetched.ccNode.bytes).equals(elf))
  assert.ok(Buffer.from(fetched.crag.bytes).equals(elf))
  assert.equal(fetched.crag.skipped, undefined)
  assert.equal(seen.length, 6)
  assert.equal(isAllowedKernelUrl('https://github.com/dofastted/vm2api/releases/download/v1.2.3/cc-node'), true)

  const blocked = await downloadReleaseKernel({
    fetchImpl: async (url) => {
      if (String(url).endsWith('/releases/latest')) {
        return new Response(
          JSON.stringify({
            tag_name: 'v9.9.9',
            assets: [
              {
                name: 'kin-kernel',
                size: 64,
                url: 'https://api.github.com/repos/dofastted/vm2api/releases/assets/4',
              },
              {
                name: 'cli-node',
                size: 64,
                url: 'https://api.github.com/repos/dofastted/vm2api/releases/assets/5',
              },
              {
                name: 'cc-node',
                size: 64,
                url: 'https://api.github.com/repos/dofastted/vm2api/releases/assets/6',
              },
              {
                name: 'kin-kernel-crag',
                size: 64,
                url: 'https://api.github.com/repos/dofastted/vm2api/releases/assets/7',
              },
            ],
          }),
          { status: 200 },
        )
      }
      return new Response(null, { status: 302, headers: { location: 'http://127.0.0.1/secret' } })
    },
  })
  assert.equal(blocked.ok, false)
  assert.equal(blocked.code, 'kernel_redirect_blocked')
  assert.equal(
    await downloadReleaseKernel({
      tag: 'v1.2;rm',
      fetchImpl: async () => {
        throw new Error('fetched')
      },
    }).then((r) => r.code),
    'kernel_tag_invalid',
  )
})

test('downloadReleaseKernel treats absent cc-node and kin-kernel-crag as optional compatibility assets', async () => {
  const elf = fakeElf64Amd64()
  const v15Fetch = async (url) => {
    const href = String(url)
    if (href.endsWith('/releases/tags/v1.5.1')) {
      return Response.json({
        tag_name: 'v1.5.1',
        assets: [
          {
            name: 'kin-kernel',
            size: elf.length,
            url: 'https://api.github.com/repos/dofastted/vm2api/releases/assets/1',
          },
          {
            name: 'cli-node',
            size: elf.length,
            url: 'https://api.github.com/repos/dofastted/vm2api/releases/assets/2',
          },
        ],
      })
    }
    if (href.endsWith('/releases/assets/1') || href.endsWith('/releases/assets/2')) {
      return new Response(elf, { status: 200 })
    }
    throw new Error(`unexpected ${href}`)
  }
  const v15 = await downloadReleaseKernel({ tag: 'v1.5.1', fetchImpl: v15Fetch })
  assert.equal(v15.ok, true, v15.error)
  assert.equal(v15.tag, 'v1.5.1')
  assert.equal(v15.ccNode, null)
  assert.equal(v15.crag, null)

  const badCc = await downloadReleaseKernel({
    tag: 'v1.5.1',
    fetchImpl: async (url) => {
      if (String(url).endsWith('/releases/tags/v1.5.1')) {
        return Response.json({
          tag_name: 'v1.5.1',
          assets: [
            {
              name: 'kin-kernel',
              size: elf.length,
              url: 'https://api.github.com/repos/dofastted/vm2api/releases/assets/1',
            },
            {
              name: 'cli-node',
              size: elf.length,
              url: 'https://api.github.com/repos/dofastted/vm2api/releases/assets/2',
            },
            { name: 'cc-node', size: 16, url: 'https://api.github.com/repos/dofastted/vm2api/releases/assets/3' },
          ],
        })
      }
      if (String(url).endsWith('/releases/assets/3')) return new Response(Buffer.from('not-an-elf'), { status: 200 })
      return new Response(elf, { status: 200 })
    },
  })
  assert.equal(badCc.ok, false)
  assert.equal(badCc.code, 'cc_node_not_elf')
})

test('explicit -legacy CRAG tags resolve cleanly without changing default listings', async () => {
  const assets = [
    { name: CRAG_V2_RELEASE_ASSET, size: 10, url: 'https://api.github.com/repos/dofastted/vm2api/releases/assets/1' },
  ]
  const fetchImpl = async () =>
    Response.json([
      { tag_name: 'payload-2026.11.15-crag-3.0.5-legacy', draft: false, prerelease: true, assets },
      { tag_name: 'payload-2026.11.15-crag-3.0.5', draft: false, prerelease: true, assets },
    ])
  assert.deepEqual(parseCragPayloadTag('payload-2026.11.15-crag-3.0.5-legacy'), {
    tag: 'payload-2026.11.15-crag-3.0.5-legacy',
    baseVersion: '3.0.5',
    version: '3.0.5-legacy',
    legacy: true,
  })
  await assert.rejects(fetchKernelReleaseMetadata({ kernel: 'crag', tag: 'v3.0.5-legacy', fetchImpl }), {
    code: 'kernel_source_invalid',
  })
  assert.deepEqual((await listKernelReleaseVersions({ fetchImpl })).crag, [])
  const cragReleases = ['payload-2026.11.15-crag-3.0.5-legacy', 'payload-2026.11.15-crag-3.0.5']
  assert.deepEqual((await listKernelReleaseVersions({ fetchImpl, cragReleases })).crag, [cragReleases[1]])
  assert.deepEqual((await listKernelReleaseVersions({ includeLegacy: true, fetchImpl, cragReleases })).crag, [
    'payload-2026.11.15-crag-3.0.5-legacy',
    'payload-2026.11.15-crag-3.0.5',
  ])
})
