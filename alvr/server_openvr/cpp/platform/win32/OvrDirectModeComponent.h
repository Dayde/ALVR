#pragma once
#include "CEncoder.h"
#include "alvr_server/PoseHistory.h"
#include "alvr_server/Utils.h"
#include "alvr_server/openvr_driver_wrap.h"

#include "alvr_server/bindings.h"

#include <mutex>

class OvrDirectModeComponent : public vr::IVRDriverDirectModeComponent {
public:
    OvrDirectModeComponent(
        std::shared_ptr<CD3DRender> pD3DRender, std::shared_ptr<PoseHistory> poseHistory
    );

    void SetEncoder(std::shared_ptr<CEncoder> pEncoder);

    /** Specific to Oculus compositor support, textures supplied must be created using this method.
     */
    virtual void CreateSwapTextureSet(
        uint32_t unPid,
        const SwapTextureSetDesc_t* pSwapTextureSetDesc,
        SwapTextureSet_t* pOutSwapTextureSet
    );

    /** Used to textures created using CreateSwapTextureSet.  Only one of the set's handles needs to
     * be used to destroy the entire set. */
    virtual void DestroySwapTextureSet(vr::SharedTextureHandle_t sharedTextureHandle);

    /** Used to purge all texture sets for a given process. */
    virtual void DestroyAllSwapTextureSets(uint32_t unPid);

    /** After Present returns, calls this to get the next index to use for rendering. */
    virtual void GetNextSwapTextureSetIndex(
        vr::SharedTextureHandle_t sharedTextureHandles[2], uint32_t (*pIndices)[2]
    );

    /** Call once per layer to draw for this frame.  One shared texture handle per eye.  Textures
     * must be created using CreateSwapTextureSet and should be alternated per frame.  Call Present
     * once all layers have been submitted. */
    virtual void SubmitLayer(const SubmitLayerPerEye_t (&perEye)[2]);

    /** Submits queued layers for display. */
    virtual void Present(vr::SharedTextureHandle_t syncTexture);

    /** Called after Present to allow driver to take more time until vsync after they've
     * successfully acquired the sync texture in Present.*/
    virtual void PostPresent(const vr::IVRDriverDirectModeComponent::Throttling_t* pThrottling);

    void CopyTexture(uint32_t layerCount);

private:
    std::shared_ptr<CD3DRender> m_pD3DRender;
    std::shared_ptr<CEncoder> m_pEncoder;
    std::shared_ptr<PoseHistory> m_poseHistory;

    // Resource for each process
    struct ProcessResource {
        ComPtr<ID3D11Texture2D> textures[3];
        HANDLE sharedHandles[3];
        uint32_t pid;
    };
    std::map<HANDLE, std::pair<ProcessResource*, int>> m_handleMap;
    std::map<ProcessResource*, uint32_t> m_swapchainIndices;

    static const int MAX_LAYERS = 10;
    int m_submitLayer;
    SubmitLayerPerEye_t m_submitLayers[MAX_LAYERS][2];
    vr::HmdQuaternion_t m_prevFramePoseRotation;
    vr::HmdQuaternion_t m_framePoseRotation;
    uint64_t m_targetTimestampNs;
    uint64_t m_prevTargetTimestampNs;

    std::mutex m_presentMutex;

    // b3w1 diagnostics: counts what can make a streamed frame wrong, reported every 5 s
    struct Diagnostics {
        uint64_t periodStartUs = 0;
        uint32_t presents = 0;
        uint32_t acquireTimeouts = 0;
        uint32_t duplicateTimestamps = 0;
        uint32_t noPoseMatch = 0;
        uint32_t layersNotFound = 0;
        uint32_t maxLayers = 0;
        uint32_t swapIndexMismatches = 0;
        uint32_t bothEyesOneSet = 0;
        uint64_t maxPresentUs = 0;
    } m_diag;
    void ReportDiagnostics();

    // b3w1 diagnostics: a grid of small cells spread over a region of a texture, copied each frame
    // and read back a few frames later so the GPU never stalls. A torn or partly black frame shows
    // as cells that turn black from one sampled frame to the next.
    struct GridProbe {
        static const int SLOTS = 4;
        static const UINT GRID = 8;  // cells per row and per column
        static const UINT CELL = 8;  // pixels per cell side
        static const UINT CELLS = GRID * GRID;
        static const uint32_t MAX_LINES = 20; // per 5 s, so a dark scene cannot flood the log
        const char* name;
        ComPtr<ID3D11Texture2D> staging[SLOTS];
        uint64_t targets[SLOTS] = {};
        bool late[SLOTS] = {};
        bool pending[SLOTS] = {};
        DXGI_FORMAT format = DXGI_FORMAT_UNKNOWN;
        int next = 0;
        bool unsupportedLogged = false;
        double lastCells[CELLS] = {};
        bool haveLast = false;
        double lastMean = -1.0;
        uint32_t blackFrames = 0;
        // per 5 s report
        double minMean = 2.0;
        uint32_t readbackMisses = 0;
        uint32_t cellsTurnedBlackFrames = 0;
        uint32_t lines = 0;

        GridProbe(const char* name)
            : name(name) { }
        void Sample(
            ID3D11DeviceContext* ctx,
            ID3D11Texture2D* tex,
            const vr::VRTextureBounds_t& bounds,
            uint64_t target,
            bool lateFrame
        );
        void Read(const D3D11_MAPPED_SUBRESOURCE& mapped, int slot);
        void ResetPeriod();
    };
    GridProbe m_leftProbe { "SteamVR left eye" };
    GridProbe m_rightProbe { "SteamVR right eye" };
    GridProbe m_encoderProbe { "encoder input" };
    // The current Present came late or waited for a slow encode: SteamVR may have rendered ahead
    bool m_stepLate = false;
    uint32_t m_latePresents = 0;

    // b3w1 diagnostics: steps of the current Present, logged when it is slow
    uint64_t m_lastPresentStartUs = 0;
    uint64_t m_stepWaitEncodeUs = 0;
    uint64_t m_stepRenderUs = 0;
    int m_stepTextureIndex[2] = { -1, -1 };
};
