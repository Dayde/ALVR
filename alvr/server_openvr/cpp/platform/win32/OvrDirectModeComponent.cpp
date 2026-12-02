#include "OvrDirectModeComponent.h"

#include <algorithm>
#include <cmath>
#include <cstring>

OvrDirectModeComponent::OvrDirectModeComponent(
    std::shared_ptr<CD3DRender> pD3DRender, std::shared_ptr<PoseHistory> poseHistory
)
    : m_pD3DRender(pD3DRender)
    , m_poseHistory(poseHistory)
    , m_submitLayer(0) { }

void OvrDirectModeComponent::SetEncoder(std::shared_ptr<CEncoder> pEncoder) {
    m_pEncoder = pEncoder;
}

/** Specific to Oculus compositor support, textures supplied must be created using this method. */
void OvrDirectModeComponent::CreateSwapTextureSet(
    uint32_t unPid,
    const SwapTextureSetDesc_t* pSwapTextureSetDesc,
    SwapTextureSet_t* pOutSwapTextureSet
) {
    Debug(
        "OvrDirectModeComponent::CreateSwapTextureSet pid=%d Format=%d %dx%d SampleCount=%d",
        unPid,
        pSwapTextureSetDesc->nFormat,
        pSwapTextureSetDesc->nWidth,
        pSwapTextureSetDesc->nHeight,
        pSwapTextureSetDesc->nSampleCount
    );

    // HRESULT hr = D3D11CreateDevice(pAdapter, D3D_DRIVER_TYPE_HARDWARE, NULL, creationFlags, NULL,
    // 0, D3D11_SDK_VERSION, &pDevice, &eFeatureLevel, &pContext);

    D3D11_TEXTURE2D_DESC SharedTextureDesc = {};
    DXGI_FORMAT format = (DXGI_FORMAT)pSwapTextureSetDesc->nFormat;
    SharedTextureDesc.BindFlags = D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET;
    if (format == DXGI_FORMAT_R32G8X24_TYPELESS || format == DXGI_FORMAT_R32_TYPELESS) {
        SharedTextureDesc.BindFlags = D3D11_BIND_DEPTH_STENCIL;
    }
    SharedTextureDesc.ArraySize = 1;
    SharedTextureDesc.MipLevels = 1;
    SharedTextureDesc.SampleDesc.Count
        = pSwapTextureSetDesc->nSampleCount == 0 ? 1 : pSwapTextureSetDesc->nSampleCount;
    SharedTextureDesc.SampleDesc.Quality = 0;
    SharedTextureDesc.Usage = D3D11_USAGE_DEFAULT;
    SharedTextureDesc.Format = format;

    // Some(or all?) applications request larger texture than we specified in
    // GetRecommendedRenderTargetSize. But, we must create textures in requested size to prevent
    // cropped output. And then we must shrink texture to H.264 movie size.
    SharedTextureDesc.Width = pSwapTextureSetDesc->nWidth;
    SharedTextureDesc.Height = pSwapTextureSetDesc->nHeight;

    // SharedTextureDesc.MiscFlags = D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX |
    // D3D11_RESOURCE_MISC_SHARED_NTHANDLE;
    SharedTextureDesc.MiscFlags = D3D11_RESOURCE_MISC_SHARED;

    ProcessResource* processResource = new ProcessResource();
    processResource->pid = unPid;
    m_swapchainIndices[processResource] = 0;

    for (int i = 0; i < 3; i++) {
        HRESULT hr = m_pD3DRender->GetDevice()->CreateTexture2D(
            &SharedTextureDesc, NULL, &processResource->textures[i]
        );
        // LogDriver("texture%d %p res:%d %s", i, texture[i], hr, GetDxErrorStr(hr).c_str());
        if (FAILED(hr)) {
            Error("CreateSwapTextureSet CreateTexture2D %p %ls", hr, GetErrorStr(hr).c_str());
            m_swapchainIndices.erase(processResource);
            delete processResource;
            break;
        }

        IDXGIResource* pResource;
        hr = processResource->textures[i]->QueryInterface(
            __uuidof(IDXGIResource), (void**)&pResource
        );
        if (FAILED(hr)) {
            Error("CreateSwapTextureSet QueryInterface %p %ls", hr, GetErrorStr(hr).c_str());
            m_swapchainIndices.erase(processResource);
            delete processResource;
            break;
        }
        // LogDriver("QueryInterface %p res:%d %s", pResource, hr, GetDxErrorStr(hr).c_str());

        hr = pResource->GetSharedHandle(&processResource->sharedHandles[i]);
        if (FAILED(hr)) {
            Error("CreateSwapTextureSet GetSharedHandle %p %ls", hr, GetErrorStr(hr).c_str());
            m_swapchainIndices.erase(processResource);
            delete processResource;
            pResource->Release();
            break;
        }
        // LogDriver("GetSharedHandle %p res:%d %s", processResource->sharedHandles[i], hr,
        // GetDxErrorStr(hr).c_str());

        m_handleMap.insert(
            std::make_pair(processResource->sharedHandles[i], std::make_pair(processResource, i))
        );

        pOutSwapTextureSet->rSharedTextureHandles[i]
            = (vr::SharedTextureHandle_t)processResource->sharedHandles[i];

        pResource->Release();

        Debug("Created Texture %d %p", i, processResource->sharedHandles[i]);
    }
    // m_processMap.insert(std::pair<uint32_t, ProcessResource *>(unPid, processResource));
}

/** Used to textures created using CreateSwapTextureSet.  Only one of the set's handles needs to be
 * used to destroy the entire set. */
void OvrDirectModeComponent::DestroySwapTextureSet(vr::SharedTextureHandle_t sharedTextureHandle) {
    Debug("OvrDirectModeComponent::DestroySwapTextureSet %p", sharedTextureHandle);

    auto it = m_handleMap.find((HANDLE)sharedTextureHandle);
    if (it != m_handleMap.end()) {
        // Release all reference (a bit forcible)
        ProcessResource* p = it->second.first;
        m_handleMap.erase(p->sharedHandles[0]);
        m_handleMap.erase(p->sharedHandles[1]);
        m_handleMap.erase(p->sharedHandles[2]);
        m_swapchainIndices.erase(p);
        delete p;
    } else {
        Debug("Requested to destroy not managing texture. handle:%p", sharedTextureHandle);
    }
}

/** Used to purge all texture sets for a given process. */
void OvrDirectModeComponent::DestroyAllSwapTextureSets(uint32_t unPid) {
    Debug("OvrDirectModeComponent::DestroyAllSwapTextureSets pid=%d", unPid);

    for (auto it = m_handleMap.begin(); it != m_handleMap.end();) {
        if (it->second.first->pid == unPid) {
            if (it->second.second == 0) {
                m_swapchainIndices.erase(it->second.first);
                delete it->second.first;
            }
            m_handleMap.erase(it++);
        } else {
            ++it;
        }
    }
}

/** After Present returns, calls this to get the next index to use for rendering. */
void OvrDirectModeComponent::GetNextSwapTextureSetIndex(
    vr::SharedTextureHandle_t sharedTextureHandles[2], uint32_t (*pIndices)[2]
) {
    Debug("OvrDirectModeComponent::GetNextSwapTextureSetIndex");

    auto left = m_handleMap.find((HANDLE)sharedTextureHandles[0]);
    auto right = m_handleMap.find((HANDLE)sharedTextureHandles[1]);
    if (left != m_handleMap.end() && right != m_handleMap.end()
        && left->second.first == right->second.first) {
        m_diag.bothEyesOneSet++;
    }

    for (int eye = 0; eye < 2; eye++) {
        auto it = m_handleMap.find((HANDLE)sharedTextureHandles[eye]);
        if (it == m_handleMap.end()) {
            continue;
        }
        auto& idx = m_swapchainIndices[it->second.first];
        idx = (idx + 1) % 3;
        if (pIndices) {
            // v20.14.1 returned the index the compositor passed in, plus one
            if (idx != ((*pIndices)[eye] + 1) % 3) {
                m_diag.swapIndexMismatches++;
            }
            (*pIndices)[eye] = idx;
        }
    }
}

/** Call once per layer to draw for this frame.  One shared texture handle per eye.  Textures must
 * be created using CreateSwapTextureSet and should be alternated per frame.  Call Present once all
 * layers have been submitted. */
void OvrDirectModeComponent::SubmitLayer(const SubmitLayerPerEye_t (&perEye)[2]) {
    Debug("OvrDirectModeComponent::SubmitLayer");

    m_presentMutex.lock();

    // mHmdPose is the same pose for both eyes, getting the eye view pose
    //  requires some records keeping, unfortunately (m_eyeToHead)
    auto pPose = &perEye[0].mHmdPose;

    if (m_submitLayer == 0) {
        // Detect FrameIndex of submitted frame by pPose.
        // This is important part to achieve smooth headtracking.
        // We search for history of TrackingInfo and find the TrackingInfo which have nearest matrix
        // value.

        auto pose = m_poseHistory->GetBestPoseMatch(*pPose);
        if (pose) {
            // found the frameIndex
            m_prevTargetTimestampNs = m_targetTimestampNs;
            m_targetTimestampNs = pose->targetTimestampNs;

            m_prevFramePoseRotation = m_framePoseRotation;
            m_framePoseRotation.x = pose->motion.pose.orientation.x;
            m_framePoseRotation.y = pose->motion.pose.orientation.y;
            m_framePoseRotation.z = pose->motion.pose.orientation.z;
            m_framePoseRotation.w = pose->motion.pose.orientation.w;
        } else {
            m_targetTimestampNs = 0;
            m_framePoseRotation = HmdQuaternion_Init(0.0, 0.0, 0.0, 0.0);
        }
    }
    if (m_submitLayer < MAX_LAYERS) {
        m_submitLayers[m_submitLayer][0] = perEye[0];
        m_submitLayers[m_submitLayer][1] = perEye[1];
        m_submitLayer++;
    } else {
        Warn("Too many layers submitted!");
    }

    // CopyTexture();

    m_presentMutex.unlock();
}

/** Submits queued layers for display. */
void OvrDirectModeComponent::Present(vr::SharedTextureHandle_t syncTexture) {
    Debug("OvrDirectModeComponent::Present");

    uint64_t lockStartUs = GetTimestampUs();
    m_presentMutex.lock();
    uint64_t presentStartUs = GetTimestampUs();
    uint64_t sincePreviousUs = m_lastPresentStartUs ? presentStartUs - m_lastPresentStartUs : 0;
    m_lastPresentStartUs = presentStartUs;
    m_stepWaitEncodeUs = 0;
    m_stepRenderUs = 0;
    m_stepTextureIndex[0] = -1;
    m_stepTextureIndex[1] = -1;
    // Two frames at 90 Hz: SteamVR's WaitForAcquire has likely given up on the previous frame
    m_stepLate = sincePreviousUs > 22'000;
    uint64_t acquireUs = 0;
    m_diag.presents++;
    if (m_targetTimestampNs == 0) {
        m_diag.noPoseMatch++;
    } else if (m_prevTargetTimestampNs == m_targetTimestampNs) {
        m_diag.duplicateTimestamps++;
    }

    ReportPresent(m_targetTimestampNs, 0);

    bool useMutex = true;

    IDXGIKeyedMutex* pKeyedMutex = NULL;

    uint32_t layerCount = m_submitLayer;
    m_submitLayer = 0;

    if (m_prevTargetTimestampNs == m_targetTimestampNs) {
        Debug("Discard duplicated frame. FrameIndex=%llu (Ignoring)", m_targetTimestampNs);
        // return;
    }

    ID3D11Texture2D* pSyncTexture = m_pD3DRender->GetSharedTexture((HANDLE)syncTexture);
    if (!pSyncTexture) {
        Warn("[VDispDvr] SyncTexture is NULL!");
        m_presentMutex.unlock();
        return;
    }

    if (useMutex) {
        // Access to shared texture must be wrapped in AcquireSync/ReleaseSync
        // to ensure the compositor has finished rendering to it before it gets used.
        // This enforces scheduling of work on the gpu between processes.
        if (SUCCEEDED(pSyncTexture->QueryInterface(__uuidof(IDXGIKeyedMutex), (void**)&pKeyedMutex)
            )) {
            // TODO: Reasonable timeout and timeout handling
            uint64_t acquireStartUs = GetTimestampUs();
            HRESULT hr = pKeyedMutex->AcquireSync(0, 10);
            acquireUs = GetTimestampUs() - acquireStartUs;
            if (hr != S_OK) {
                Debug(
                    "[VDispDvr] ACQUIRESYNC FAILED!!! hr=%d %p %ls", hr, hr, GetErrorStr(hr).c_str()
                );
                Info(
                    "[b3w1 diag] sync texture not acquired (hr=0x%08x) after %.1f ms, frame not "
                    "sent; lock wait %.1f ms, %.1f ms since previous Present",
                    (unsigned)hr,
                    acquireUs / 1000.0,
                    (presentStartUs - lockStartUs) / 1000.0,
                    sincePreviousUs / 1000.0
                );
                m_diag.acquireTimeouts++;
                ReportDiagnostics();
                pKeyedMutex->Release();
                m_presentMutex.unlock();
                return;
            }
        }
    }

    CopyTexture(layerCount);

    if (useMutex) {
        if (pKeyedMutex) {
            pKeyedMutex->ReleaseSync(0);
            pKeyedMutex->Release();
        }
    }

    ReportComposed(m_targetTimestampNs, 0);

    if (m_pEncoder) {
        m_pEncoder->NewFrameReady();
    }

    uint64_t presentUs = GetTimestampUs() - presentStartUs;
    uint64_t lockWaitUs = presentStartUs - lockStartUs;
    // 90 Hz is 11.1 ms per frame: log a Present that takes two frames, or comes after a gap of
    // three, with where the time went
    if (presentUs + lockWaitUs > 20'000 || sincePreviousUs > 33'000) {
        uint64_t stepsUs = acquireUs + m_stepWaitEncodeUs + m_stepRenderUs;
        Info(
            "[b3w1 diag] slow Present %.1f ms: lock wait %.1f, sync texture %.1f, wait for "
            "previous encode %.1f, render to encoder texture %.1f, rest %.1f; %.1f ms since "
            "previous Present; textures L%d R%d, %u layers, target %llu%s",
            (presentUs + lockWaitUs) / 1000.0,
            lockWaitUs / 1000.0,
            acquireUs / 1000.0,
            m_stepWaitEncodeUs / 1000.0,
            m_stepRenderUs / 1000.0,
            (presentUs > stepsUs ? presentUs - stepsUs : 0) / 1000.0,
            sincePreviousUs / 1000.0,
            m_stepTextureIndex[0],
            m_stepTextureIndex[1],
            layerCount,
            (unsigned long long)m_targetTimestampNs,
            m_prevTargetTimestampNs == m_targetTimestampNs ? " (duplicate)" : ""
        );
    }
    if (presentUs > m_diag.maxPresentUs) {
        m_diag.maxPresentUs = presentUs;
    }
    if (layerCount > m_diag.maxLayers) {
        m_diag.maxLayers = layerCount;
    }
    ReportDiagnostics();

    m_presentMutex.unlock();
}

void OvrDirectModeComponent::ReportDiagnostics() {
    uint64_t nowUs = GetTimestampUs();
    if (m_diag.periodStartUs == 0) {
        m_diag.periodStartUs = nowUs;
        return;
    }
    if (nowUs - m_diag.periodStartUs < 5'000'000) {
        return;
    }
    Info(
        "[b3w1 diag] %.1f s: %u presents, %u sync texture timeouts (frame not sent), %u "
        "duplicate timestamps, %u without matched pose, %u layers not found, max %u layers, %u "
        "swap index mismatches, %u frames with both eyes in one set, max Present %.1f ms",
        (nowUs - m_diag.periodStartUs) / 1e6,
        m_diag.presents,
        m_diag.acquireTimeouts,
        m_diag.duplicateTimestamps,
        m_diag.noPoseMatch,
        m_diag.layersNotFound,
        m_diag.maxLayers,
        m_diag.swapIndexMismatches,
        m_diag.bothEyesOneSet,
        m_diag.maxPresentUs / 1000.0
    );
    Info(
        "[b3w1 diag] grid: %u late Presents; frames with cells turning black: left %u, right %u, "
        "encoder input %u; darkest whole-grid mean %.3f / %.3f / %.3f; readbacks missed %u / %u / "
        "%u",
        m_latePresents,
        m_leftProbe.cellsTurnedBlackFrames,
        m_rightProbe.cellsTurnedBlackFrames,
        m_encoderProbe.cellsTurnedBlackFrames,
        m_leftProbe.minMean,
        m_rightProbe.minMean,
        m_encoderProbe.minMean,
        m_leftProbe.readbackMisses,
        m_rightProbe.readbackMisses,
        m_encoderProbe.readbackMisses
    );
    m_latePresents = 0;
    m_leftProbe.ResetPeriod();
    m_rightProbe.ResetPeriod();
    m_encoderProbe.ResetPeriod();
    m_diag = Diagnostics();
    m_diag.periodStartUs = nowUs;
}

void OvrDirectModeComponent::PostPresent(const vr::IVRDriverDirectModeComponent::Throttling_t*) {
    Debug("OvrDirectModeComponent::PostPresent");

    WaitForVSync();
}

void OvrDirectModeComponent::CopyTexture(uint32_t layerCount) {

    uint64_t presentationTime = GetTimestampUs();

    ID3D11Texture2D* pTexture[MAX_LAYERS][2];
    ComPtr<ID3D11Texture2D> Texture[MAX_LAYERS][2];
    vr::VRTextureBounds_t bounds[MAX_LAYERS][2];
    vr::HmdMatrix34_t poses[MAX_LAYERS];

    for (uint32_t i = 0; i < layerCount; i++) {
        // Find left eye texture.
        HANDLE leftEyeTexture = (HANDLE)m_submitLayers[i][0].hTexture;
        auto it = m_handleMap.find(leftEyeTexture);
        if (it == m_handleMap.end()) {
            // Ignore this layer.
            m_diag.layersNotFound++;
            Debug(
                "Submitted texture is not found on HandleMap. eye=right layer=%d/%d Texture "
                "Handle=%p",
                i,
                layerCount,
                leftEyeTexture
            );
        } else {
            Texture[i][0] = it->second.first->textures[it->second.second];
            if (i == 0) {
                m_stepTextureIndex[0] = it->second.second;
            }
            D3D11_TEXTURE2D_DESC desc;
            Texture[i][0]->GetDesc(&desc);

            // Find right eye texture.
            HANDLE rightEyeTexture = (HANDLE)m_submitLayers[i][1].hTexture;
            it = m_handleMap.find(rightEyeTexture);
            if (it == m_handleMap.end()) {
                // Ignore this layer
                m_diag.layersNotFound++;
                Debug(
                    "Submitted texture is not found on HandleMap. eye=left layer=%d/%d Texture "
                    "Handle=%p",
                    i,
                    layerCount,
                    rightEyeTexture
                );
                Texture[i][0].Reset();
            } else {
                Texture[i][1] = it->second.first->textures[it->second.second];
                if (i == 0) {
                    m_stepTextureIndex[1] = it->second.second;
                }
            }
        }

        pTexture[i][0] = Texture[i][0].Get();
        pTexture[i][1] = Texture[i][1].Get();
        bounds[i][0] = m_submitLayers[i][0].bounds;
        bounds[i][1] = m_submitLayers[i][1].bounds;
        poses[i] = m_submitLayers[i][0].mHmdPose;
    }

    // This can go away, but is useful to see it as a separate packet on the gpu in traces.
    m_pD3DRender->GetContext()->Flush();

    if (m_pEncoder) {
        // Wait for the encoder to be ready.  This is important because the encoder thread
        // blocks on transmit which uses our shared d3d context (which is not thread safe).
        uint64_t waitStartUs = GetTimestampUs();
        m_pEncoder->WaitForEncode();
        uint64_t renderStartUs = GetTimestampUs();
        m_stepWaitEncodeUs = renderStartUs - waitStartUs;
        // Waiting more than a frame for the encoder holds the sync texture past SteamVR's timeout
        if (m_stepWaitEncodeUs > 11'000) {
            m_stepLate = true;
        }
        if (m_stepLate) {
            m_latePresents++;
        }

        std::string debugText;

        uint64_t submitFrameIndex = m_targetTimestampNs;

        // Copy entire texture to staging so we can read the pixels to send to remote device.
        m_pEncoder->CopyToStaging(
            pTexture,
            bounds,
            poses,
            layerCount,
            false,
            presentationTime,
            submitFrameIndex,
            "",
            debugText
        );

        m_pD3DRender->GetContext()->Flush();
        m_stepRenderUs = GetTimestampUs() - renderStartUs;

        // Still inside the sync texture's AcquireSync, and before the encoder thread starts. The
        // encoder input is exactly what gets encoded; the SteamVR textures say whether it was
        // already wrong there.
        auto ctx = m_pD3DRender->GetContext();
        if (layerCount > 0 && pTexture[0][0]) {
            m_leftProbe.Sample(ctx, pTexture[0][0], bounds[0][0], submitFrameIndex, m_stepLate);
        }
        if (layerCount > 0 && pTexture[0][1]) {
            m_rightProbe.Sample(ctx, pTexture[0][1], bounds[0][1], submitFrameIndex, m_stepLate);
        }
        auto encoderInput = m_pEncoder->GetInputTexture();
        if (encoderInput) {
            vr::VRTextureBounds_t whole = { 0.0f, 0.0f, 1.0f, 1.0f };
            m_encoderProbe.Sample(ctx, encoderInput.Get(), whole, submitFrameIndex, m_stepLate);
        }
    }
}

static float HalfToFloat(uint16_t h) {
    uint32_t sign = (h >> 15) & 1, exponent = (h >> 10) & 0x1f, mantissa = h & 0x3ff;
    float value;
    if (exponent == 0) {
        value = mantissa / 1024.0f / 16384.0f;
    } else if (exponent == 31) {
        value = 65504.0f;
    } else {
        value = ldexpf(1.0f + mantissa / 1024.0f, (int)exponent - 15);
    }
    return sign ? -value : value;
}

// Mean of the colour channels in 0..1 over a size x size square at (x0, y0), or -1 for a format
// this can't read
static double MeanBrightness(
    const D3D11_MAPPED_SUBRESOURCE& mapped, DXGI_FORMAT format, UINT x0, UINT y0, UINT size
) {
    double sum = 0;
    for (UINT y = y0; y < y0 + size; y++) {
        const uint8_t* row = (const uint8_t*)mapped.pData + y * mapped.RowPitch;
        for (UINT x = x0; x < x0 + size; x++) {
            switch (format) {
            case DXGI_FORMAT_R8G8B8A8_TYPELESS:
            case DXGI_FORMAT_R8G8B8A8_UNORM:
            case DXGI_FORMAT_R8G8B8A8_UNORM_SRGB:
            case DXGI_FORMAT_B8G8R8A8_TYPELESS:
            case DXGI_FORMAT_B8G8R8A8_UNORM:
            case DXGI_FORMAT_B8G8R8A8_UNORM_SRGB:
            case DXGI_FORMAT_B8G8R8X8_TYPELESS:
            case DXGI_FORMAT_B8G8R8X8_UNORM:
            case DXGI_FORMAT_B8G8R8X8_UNORM_SRGB: {
                const uint8_t* p = row + x * 4;
                sum += (p[0] + p[1] + p[2]) / (3.0 * 255.0);
                break;
            }
            case DXGI_FORMAT_R10G10B10A2_TYPELESS:
            case DXGI_FORMAT_R10G10B10A2_UNORM: {
                uint32_t v = ((const uint32_t*)row)[x];
                sum += ((v & 0x3ff) + ((v >> 10) & 0x3ff) + ((v >> 20) & 0x3ff)) / (3.0 * 1023.0);
                break;
            }
            case DXGI_FORMAT_R16G16B16A16_TYPELESS:
            case DXGI_FORMAT_R16G16B16A16_FLOAT: {
                const uint16_t* p = (const uint16_t*)row + x * 4;
                sum += (HalfToFloat(p[0]) + HalfToFloat(p[1]) + HalfToFloat(p[2])) / 3.0;
                break;
            }
            default:
                return -1.0;
            }
        }
    }
    return sum / (size * size);
}

void OvrDirectModeComponent::GridProbe::ResetPeriod() {
    minMean = 2.0;
    readbackMisses = 0;
    cellsTurnedBlackFrames = 0;
    lines = 0;
}

void OvrDirectModeComponent::GridProbe::Read(const D3D11_MAPPED_SUBRESOURCE& mapped, int slot) {
    const double BLACK = 0.01, LIT = 0.05;
    double cells[CELLS];
    double sum = 0;
    int black = 0, turnedBlack = 0;
    for (UINT i = 0; i < CELLS; i++) {
        double m = MeanBrightness(mapped, format, (i % GRID) * CELL, (i / GRID) * CELL, CELL);
        if (m < 0) {
            if (!unsupportedLogged) {
                Info("[b3w1 diag] %s: cannot read format %d", name, format);
                unsupportedLogged = true;
            }
            return;
        }
        cells[i] = m;
        sum += m;
        if (m < BLACK) {
            black++;
            if (haveLast && lastCells[i] >= LIT) {
                turnedBlack++;
            }
        }
    }
    double mean = sum / CELLS;
    if (mean < minMean) {
        minMean = mean;
    }

    // One row of the grid per group, top to bottom: X turned black in this frame, x was already
    // black, . is lit
    char map[CELLS + GRID];
    int n = 0;
    for (UINT i = 0; i < CELLS; i++) {
        if (i > 0 && i % GRID == 0) {
            map[n++] = '/';
        }
        bool isBlack = cells[i] < BLACK;
        map[n++] = !isBlack ? '.' : (haveLast && lastCells[i] >= LIT ? 'X' : 'x');
    }
    map[n] = 0;

    // Two cells, so one dark object moving across a cell edge does not count
    if (turnedBlack >= 2) {
        cellsTurnedBlackFrames++;
        if (lines++ < MAX_LINES) {
            Info(
                "[b3w1 diag] %s: %d cells turned black, %d of %u black, grid mean %.3f (previous "
                "%.3f)%s, target %llu, grid %s",
                name,
                turnedBlack,
                black,
                CELLS,
                mean,
                lastMean,
                late[slot] ? ", after a late Present" : "",
                (unsigned long long)targets[slot],
                map
            );
        }
    } else if (late[slot] && lines++ < MAX_LINES) {
        double darkest = 2.0;
        for (UINT i = 0; i < CELLS; i++) {
            darkest = cells[i] < darkest ? cells[i] : darkest;
        }
        Info(
            "[b3w1 diag] %s after a late Present: no cells turned black, %d of %u black, darkest "
            "cell %.3f, grid mean %.3f, target %llu",
            name,
            black,
            CELLS,
            darkest,
            mean,
            (unsigned long long)targets[slot]
        );
    }

    if (mean < BLACK) {
        if (lastMean >= LIT) {
            Info(
                "[b3w1 diag] %s went black: grid mean %.3f (previous %.3f), target %llu",
                name,
                mean,
                lastMean,
                (unsigned long long)targets[slot]
            );
        }
        blackFrames++;
    } else if (blackFrames > 0 && mean >= LIT) {
        Info(
            "[b3w1 diag] %s back from black after %u sampled frames: grid mean %.3f, target %llu",
            name,
            blackFrames,
            mean,
            (unsigned long long)targets[slot]
        );
        blackFrames = 0;
    }
    lastMean = mean;
    memcpy(lastCells, cells, sizeof(cells));
    haveLast = true;
}

void OvrDirectModeComponent::GridProbe::Sample(
    ID3D11DeviceContext* ctx,
    ID3D11Texture2D* tex,
    const vr::VRTextureBounds_t& bounds,
    uint64_t target,
    bool lateFrame
) {
    D3D11_TEXTURE2D_DESC desc;
    tex->GetDesc(&desc);
    // The region the bounds select; SteamVR may flip it, so order the edges
    float u0 = (std::min)(bounds.uMin, bounds.uMax), u1 = (std::max)(bounds.uMin, bounds.uMax);
    float v0 = (std::min)(bounds.vMin, bounds.vMax), v1 = (std::max)(bounds.vMin, bounds.vMax);
    UINT left = (UINT)((std::max)(0.0f, u0) * desc.Width);
    UINT top = (UINT)((std::max)(0.0f, v0) * desc.Height);
    UINT right = (UINT)((std::min)(1.0f, u1) * desc.Width);
    UINT bottom = (UINT)((std::min)(1.0f, v1) * desc.Height);
    if (desc.SampleDesc.Count != 1 || right < left + GRID * CELL || bottom < top + GRID * CELL) {
        if (!unsupportedLogged) {
            Info(
                "[b3w1 diag] %s: cannot sample (%ux%u, %u samples, region %u,%u-%u,%u)",
                name,
                desc.Width,
                desc.Height,
                desc.SampleDesc.Count,
                left,
                top,
                right,
                bottom
            );
            unsupportedLogged = true;
        }
        return;
    }

    if (desc.Format != format) {
        ComPtr<ID3D11Device> device;
        ctx->GetDevice(&device);
        D3D11_TEXTURE2D_DESC s = {};
        s.Width = GRID * CELL;
        s.Height = GRID * CELL;
        s.MipLevels = 1;
        s.ArraySize = 1;
        s.Format = desc.Format;
        s.SampleDesc.Count = 1;
        s.Usage = D3D11_USAGE_STAGING;
        s.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
        for (int i = 0; i < SLOTS; i++) {
            staging[i].Reset();
            pending[i] = false;
            if (FAILED(device->CreateTexture2D(&s, nullptr, &staging[i]))) {
                Info("[b3w1 diag] %s: cannot create staging texture, format %d", name, desc.Format);
                format = desc.Format;
                unsupportedLogged = true;
                return;
            }
        }
        Info(
            "[b3w1 diag] %s: sampling a %ux%u grid, format %d, %ux%u, region %u,%u-%u,%u",
            name,
            GRID,
            GRID,
            desc.Format,
            desc.Width,
            desc.Height,
            left,
            top,
            right,
            bottom
        );
        format = desc.Format;
        haveLast = false;
    }
    if (!staging[next]) {
        return;
    }

    // Read the oldest sample (SLOTS frames ago) before reusing its slot
    if (pending[next]) {
        D3D11_MAPPED_SUBRESOURCE mapped;
        HRESULT hr = ctx->Map(staging[next].Get(), 0, D3D11_MAP_READ, D3D11_MAP_FLAG_DO_NOT_WAIT, &mapped);
        if (SUCCEEDED(hr)) {
            Read(mapped, next);
            ctx->Unmap(staging[next].Get(), 0);
        } else {
            readbackMisses++;
            // The next comparison would span two frames
            haveLast = false;
        }
        pending[next] = false;
    }

    // Each cell is centred in its share of the region
    UINT stepX = (right - left) / GRID, stepY = (bottom - top) / GRID;
    for (UINT i = 0; i < CELLS; i++) {
        UINT x = left + (i % GRID) * stepX + (stepX - CELL) / 2;
        UINT y = top + (i / GRID) * stepY + (stepY - CELL) / 2;
        D3D11_BOX box = { x, y, 0, x + CELL, y + CELL, 1 };
        ctx->CopySubresourceRegion(
            staging[next].Get(), 0, (i % GRID) * CELL, (i / GRID) * CELL, 0, tex, 0, &box
        );
    }
    targets[next] = target;
    late[next] = lateFrame;
    pending[next] = true;
    next = (next + 1) % SLOTS;
}
